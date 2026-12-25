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
use ta_telegram::{
    Account, Error as ReadError, PeerRef,
    tl::enums::{Message, messages::Messages},
};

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
                    let failed = match sync_batch(
                        store,
                        source,
                        peer,
                        &ids,
                        cfg,
                        &mut changes,
                        &mut rich,
                        WINDOW,
                    )
                    .await
                    {
                        Ok(BatchStatus::Continue) => false,
                        Ok(BatchStatus::Flood(e)) => {
                            changes.failed_batches += 1;
                            unread(WINDOW, &e);
                            false
                        }
                        Err(e) => {
                            changes.failed_batches += 1;
                            failed_batch(WINDOW, e);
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
    Flood(ReadError),
}

/// The words of 9.16.2 for a batch that is not checked, in each scan.
const WINDOW: &str = "Error syncing batch for chat";
const ROTATION: &str = "  \u{2192} Older-message rotation: skipped a batch after an error";

fn failed_batch(scan: &str, cause: impl std::fmt::Display) {
    ta_say::say!(Error, "telegram_backup", "{scan}: {cause}");
}

/// After a stop every batch that is left fails, and 9.x logs none of them.
fn unread(scan: &str, error: &ReadError) {
    if !matches!(error, ReadError::Stopped) {
        failed_batch(scan, error.describe());
    }
}

/// 9.x says when Telegram's rows do not line up with the ids of the request.
fn log_misaligned(ids: &[i32], reply: &Messages) {
    let rows = match reply {
        Messages::Messages(r) => &r.messages,
        Messages::Slice(r) => &r.messages,
        Messages::ChannelMessages(r) => &r.messages,
        Messages::NotModified(_) => return,
    };
    if rows.iter().map(|m| m.id()).eq(ids.iter().copied()) {
        return;
    }
    let found = |id: &&i32| {
        let mut same = rows.iter().filter(|m| m.id() == **id);
        same.any(|m| !matches!(m, Message::Empty(_)))
    };
    let unmatched = ids.len() - ids.iter().filter(found).count();
    ta_say::say!(
        Warn,
        "telegram_backup",
        "  \u{2192} Sync response misaligned for a batch ({unmatched} of {} ids unmatched) \u{2014} treating the unmatched ids as unknown this run, no deletions for them",
        ids.len()
    );
}

// No database lock spans a network read. The independent access check is
// required even for an aligned vector of explicit MessageEmpty constructors.
#[allow(clippy::too_many_arguments)]
async fn sync_batch(
    store: &Store<'_>,
    source: &impl Source,
    peer: PeerRef,
    ids: &[i32],
    cfg: &Config,
    changes: &mut Changes,
    rich: &mut rich::Expansion,
    scan: &str,
) -> Result<BatchStatus> {
    changes.checked += ids.len();
    let reply = match source.lookup(peer, ids, false).await {
        Ok(reply) => reply,
        Err(e @ ReadError::Flood { .. }) => return Ok(BatchStatus::Flood(e)),
        Err(e) => {
            changes.failed_batches += 1;
            unread(scan, &e);
            return Ok(BatchStatus::Continue);
        }
    };
    let observed = now();
    log_misaligned(ids, &reply);
    let mut batch = wire::batch(peer, ids, &reply);
    if !batch.deleted.is_empty() {
        let deleted = match source::confirmed(source, peer, &batch).await {
            Err(e @ ReadError::Flood { .. }) => return Ok(BatchStatus::Flood(e)),
            Err(e) => {
                unread(scan, &e);
                vec![]
            }
            Ok(deleted) => deleted,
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
                match sync_batch(
                    store,
                    source,
                    peer,
                    &ids,
                    cfg,
                    self.changes,
                    self.rich,
                    ROTATION,
                )
                .await
                {
                    Ok(BatchStatus::Continue) => {}
                    Ok(BatchStatus::Flood(e)) => {
                        self.changes.rotation_flood = true;
                        ta_say::say!(
                            Warn,
                            "telegram_backup",
                            "  \u{2192} Older-message rotation stopped for this run: {}; it resumes at the same message next run",
                            e.describe()
                        );
                        return Ok(());
                    }
                    Err(e) => {
                        self.changes.failed_batches += 1;
                        failed_batch(ROTATION, e);
                    }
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

/// Each batch that is not checked has one line with its cause.
#[cfg(test)]
mod log_tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque};
    use ta_telegram::{
        PeerId,
        tl::{Deserializable, Serializable, enums as e, types as t},
    };

    type Read<T> = std::result::Result<T, ReadError>;

    /// Telegram's answers, in order. After the last one, every id is missing
    /// and every reaction request has one reaction to its first message.
    #[derive(Default)]
    struct Telegram {
        lookups: RefCell<VecDeque<Read<Vec<i32>>>>,
        reactions: RefCell<VecDeque<ReadError>>,
        rich: RefCell<VecDeque<ReadError>>,
        /// The access check fails.
        closed: bool,
    }

    impl Source for Telegram {
        async fn resolve(&self, chat: i64) -> Read<PeerRef> {
            let id = PeerId::from_bot_api_dialog_id(chat).unwrap();
            Ok(id.to_ambient_ref())
        }
        async fn lookup(&self, _: PeerRef, ids: &[i32], _: bool) -> Read<Messages> {
            let answer = self.lookups.borrow_mut().pop_front();
            let rows = answer.unwrap_or_else(|| Ok(ids.to_vec()))?;
            let empty = |id| t::MessageEmpty { id, peer_id: None }.into();
            Ok(t::messages::Messages {
                messages: rows.into_iter().map(empty).collect(),
                topics: vec![],
                chats: vec![],
                users: vec![],
            }
            .into())
        }
        async fn rich(&self, _: PeerRef, _: i32) -> Read<Messages> {
            Err(self.rich.borrow_mut().pop_front().expect("one request"))
        }
        async fn confirm(&self, _: PeerRef, _: &wire::Batch<'_>) -> Read<Option<i32>> {
            if self.closed {
                return Err(rpc());
            }
            Ok(Some(0))
        }
        async fn pins(&self, _: PeerRef) -> Read<Messages> {
            unreachable!()
        }
        async fn reactions(&self, peer: PeerRef, ids: &[i32]) -> Read<e::Updates> {
            if let Some(error) = self.reactions.borrow_mut().pop_front() {
                return Err(error);
            }
            let reactions = t::MessageReactions {
                min: false,
                can_see_list: false,
                reactions_as_tags: false,
                recent_reactions: None,
                top_reactors: None,
                results: vec![
                    t::ReactionCount {
                        chosen_order: None,
                        reaction: e::Reaction::Paid,
                        count: 1,
                    }
                    .into(),
                ],
            };
            Ok(t::Updates {
                updates: vec![
                    t::UpdateMessageReactions {
                        peer: peer.id.into(),
                        msg_id: ids[0],
                        top_msg_id: None,
                        saved_peer_id: None,
                        reactions: reactions.into(),
                    }
                    .into(),
                ],
                users: vec![],
                chats: vec![],
                date: 0,
                seq: 0,
            }
            .into())
        }
    }

    /// Its name is one that Telegram chose, so no line may show it.
    fn rpc() -> ReadError {
        ReadError::Rpc {
            code: 400,
            name: "SECRET_NAME".into(),
            value: None,
        }
    }

    fn flood() -> ReadError {
        ReadError::Flood {
            seconds: 4000,
            premium: false,
        }
    }

    /// Four chats, each with 150 messages of `date`, so with two batches.
    async fn archive(date: &str, sql: &'static str) -> (Database, sqlx::SqlitePool) {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = db.clone() else {
            unreachable!()
        };
        sqlx::raw_sql(
            "UPDATE accounts SET telegram_user_id=10 WHERE id=1;
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
              (1,42,'a','private',0),(1,43,'b','private',0),(1,44,'c','private',0),(1,45,'d','private',0);",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<150)
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
              SELECT 1,c.id,i,datetime($1),0,0 FROM ids,chats c",
        )
        .bind(date)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        (db, pool)
    }

    async fn lines(db: &Database, source: &Telegram, cfg: &Config, chats: &[i64]) -> Vec<String> {
        let store = Store::new(db, 1, 10).await.unwrap();
        let log = ta_say::capture();
        run(&store, source, cfg, chats.to_vec(), false)
            .await
            .unwrap();
        log.take()
    }

    fn answers(lookups: impl IntoIterator<Item = Read<Vec<i32>>>) -> Telegram {
        Telegram {
            lookups: RefCell::new(lookups.into_iter().collect()),
            ..Telegram::default()
        }
    }

    const REFUSED: &str = "CREATE TRIGGER reject BEFORE UPDATE OF is_deleted ON messages
        WHEN NEW.id=150 BEGIN SELECT RAISE(ABORT,'synthetic'); END;";
    const NO_WRITE: &str = "archive database operation failed";

    #[tokio::test]
    async fn a_batch_that_the_window_check_skips_names_its_cause() {
        let cfg = Config::from_map([("SYNC_DELETIONS_EDITS", "true")]).unwrap();
        let line = |cause: &str| {
            format!(
                "ERROR - telegram_archive.telegram_backup - Error syncing batch for chat: {cause}"
            )
        };
        let closed = Telegram {
            closed: true,
            ..Telegram::default()
        };
        let cases = [
            (answers([Err(rpc())]), "", vec![line("Telegram RPC 400")]),
            (
                answers([Err(flood())]),
                "",
                vec![line("FloodWait of 4000s")],
            ),
            (closed, "", vec![line("Telegram RPC 400"); 2]),
            (answers([]), REFUSED, vec![line(NO_WRITE)]),
            // After a stop, no batch has a line.
            (
                answers([Err(ReadError::Stopped), Err(ReadError::Stopped)]),
                "",
                vec![],
            ),
        ];
        for (source, sql, expected) in cases {
            let (db, _) = archive("now", sql).await;
            assert_eq!(lines(&db, &source, &cfg, &[42]).await, expected);
        }
    }

    #[tokio::test]
    async fn a_reply_that_does_not_line_up_is_logged() {
        let cfg = Config::from_map([("SYNC_DELETIONS_EDITS", "true")]).unwrap();
        let (db, _) = archive("now", "").await;
        let source = answers([Ok(vec![150])]);
        assert_eq!(
            lines(&db, &source, &cfg, &[42]).await,
            [
                "WARNING - telegram_archive.telegram_backup -   \u{2192} Sync response misaligned for a batch (100 of 100 ids unmatched) \u{2014} treating the unmatched ids as unknown this run, no deletions for them"
            ]
        );
    }

    #[tokio::test]
    async fn a_batch_that_the_rotation_skips_names_its_cause() {
        let cfg = Config::from_map([
            ("SYNC_DELETIONS_EDITS", "true"),
            ("SYNC_DELETIONS_EDITS_DAYS", "1"),
            ("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", "1000"),
        ])
        .unwrap();
        let line = |cause: &str| {
            format!(
                "ERROR - telegram_archive.telegram_backup -   \u{2192} Older-message rotation: skipped a batch after an error: {cause}"
            )
        };
        let stopped = "WARNING - telegram_archive.telegram_backup -   \u{2192} Older-message rotation stopped for this run: FloodWait of 4000s; it resumes at the same message next run".to_owned();
        for (source, sql, expected) in [
            (answers([Err(rpc())]), "", line("Telegram RPC 400")),
            (answers([Err(flood())]), "", stopped),
            (answers([]), REFUSED, line(NO_WRITE)),
        ] {
            let (db, _) = archive("2020-01-01", sql).await;
            assert_eq!(lines(&db, &source, &cfg, &[42]).await, [expected]);
        }
    }

    /// A rich message of chat 42 that arrived in part, with an edit.
    fn partial(id: i32) -> e::Message {
        let mut raw = vec![0; 8];
        raw.extend(id.to_bytes());
        raw.extend(e::Peer::from(PeerId::user(42).unwrap()).to_bytes());
        raw.extend(10_i32.to_bytes());
        raw.extend(String::new().to_bytes());
        let mut message = t::Message::from_bytes(&raw).unwrap();
        message.edit_date = Some(1_700_000_000);
        let tree = t::RichMessage {
            rtl: false,
            part: true,
            photos: vec![],
            documents: vec![],
            blocks: vec![],
        };
        message.rich_message = Some(tree.into());
        message.into()
    }

    // The client logs a FloodWait itself (ta-telegram, messages.rs), so there
    // is no second line for it here. It also ends the requests of the batch.
    #[tokio::test]
    async fn a_partial_rich_message_that_stays_partial_names_its_cause() {
        let (db, _) = archive("now", "").await;
        let store = Store::new(&db, 1, 10).await.unwrap();
        let line = "WARNING - telegram_archive.telegram_backup - Could not fetch the rest of a partial rich message: Telegram RPC 400";
        let reply: Messages = t::messages::Messages {
            messages: vec![partial(1), partial(2)],
            topics: vec![],
            chats: vec![],
            users: vec![],
        }
        .into();
        for (errors, expected) in [
            (vec![rpc(), rpc()], vec![line; 2]),
            (vec![rpc(), flood()], vec![line]),
            (vec![flood()], vec![]),
            (vec![ReadError::Stopped, ReadError::Stopped], vec![]),
        ] {
            let source = Telegram {
                rich: RefCell::new(errors.into()),
                ..Telegram::default()
            };
            let peer = source.resolve(42).await.unwrap();
            let mut batch = wire::batch(peer, &[1, 2], &reply);
            let log = ta_say::capture();
            rich::Expansion::default()
                .complete(&store, &source, peer, &mut batch)
                .await
                .unwrap();
            assert_eq!(log.take(), expected);
            assert!(source.rich.borrow().is_empty());
        }
    }

    fn resweep() -> Config {
        Config::from_map([
            ("REACTION_RESWEEP_DAYS", "1"),
            ("REACTION_RESWEEP_BATCH_DELAY_SECONDS", "0"),
        ])
        .unwrap()
    }

    // 9.x ends the chat at the first one, so a chat has one line.
    #[tokio::test]
    async fn a_reaction_write_that_fails_has_one_line_for_each_chat() {
        let refused = "CREATE TRIGGER reject BEFORE INSERT ON reactions WHEN NEW.chat_id<44
            BEGIN SELECT RAISE(ABORT,'synthetic'); END;";
        let (db, _) = archive("now", refused).await;
        let line = format!(
            "ERROR - telegram_archive.telegram_backup - Error checking the reactions of a chat: {NO_WRITE}."
        );
        let source = Telegram::default();
        assert_eq!(
            lines(&db, &source, &resweep(), &[42, 43, 44]).await,
            [line.clone(), line]
        );
    }

    #[tokio::test]
    async fn a_flood_wait_of_the_reaction_check_is_logged() {
        let paused = |request| {
            format!(
                "WARNING - telegram_archive.telegram_backup - Reaction resweep hit a {request} FloodWait (0s); pausing, will resume once it expires (within this run if it ends sooner)"
            )
        };
        let short = || ReadError::Flood {
            seconds: 0,
            premium: false,
        };
        let (db, _) = archive("now", "").await;
        let store = Store::new(&db, 1, 10).await.unwrap();
        let cfg = resweep();
        // The second chat's reactions are refused, so its messages are read.
        let source = answers([Err(short())]);
        *source.reactions.borrow_mut() = [short(), rpc(), short()].into();
        let mut cycle = Cycle::load(&store, &cfg.listener).await;
        let mut changes = Changes::default();
        let log = ta_say::capture();
        for chat in [42, 43, 44, 45] {
            let peer = source.resolve(chat).await.unwrap();
            cycle
                .refresh(&store, &source, peer, &mut changes)
                .await
                .unwrap();
            // The database needs the real clock, so only the pause is skipped.
            tokio::time::pause();
            tokio::time::advance(std::time::Duration::from_secs(3)).await;
            tokio::time::resume();
        }
        assert_eq!(
            log.take(),
            [
                paused("getMessagesReactions"),
                paused("get_messages"),
                "WARNING - telegram_archive.telegram_backup - Reaction resweep hit a getMessagesReactions FloodWait (0s) \u{2014} flood #3 this run; deferring the rest of this run's resweep".into(),
            ]
        );
        cycle.finish(&store, changes.deferred).await;
        assert_eq!(
            log.take(),
            [
                "WARNING - telegram_archive.telegram_backup - Reaction resweep deferred 4 dialogs to the next run after FloodWaits; 0 dialogs are done this cycle"
            ]
        );
    }

    #[tokio::test]
    async fn a_reaction_cycle_that_cannot_be_saved_names_its_cause() {
        let refused = "CREATE TRIGGER reject BEFORE INSERT ON metadata
            WHEN NEW.key='reaction_resweep_cycle_done' BEGIN SELECT RAISE(ABORT,'synthetic'); END;";
        let (db, _) = archive("now", refused).await;
        let source = Telegram::default();
        assert_eq!(
            lines(&db, &source, &resweep(), &[42]).await,
            [format!(
                "WARNING - telegram_archive.telegram_backup - Could not persist reaction resweep cycle state: {NO_WRITE}"
            )]
        );
    }
}
