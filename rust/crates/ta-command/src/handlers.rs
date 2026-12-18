use crate::{Environment, Export, ExportChat, Html, Import, Merge, Window};
use std::io::Write;
use ta_config::Config;

/// Writers belong to the invocation. Keep JSON and other machine output on
/// stdout, and messages about progress or errors on stderr.
pub struct Context<'a> {
    pub config: &'a Config,
    pub env: &'a Environment,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

/// Only pass diagnostics safe to print. Do not forward raw database,
/// filesystem or transport errors that may contain account or row data.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Failed(String),
    Refused(String),
    /// The handler already reported the problem.
    Reported,
    /// A write failed because its reader went away, as with `| head`. The
    /// command ends quietly with `ta_say::CLOSED`.
    Closed,
}

impl Failure {
    pub fn failed(message: &str) -> Self {
        Self::Failed(message.to_owned())
    }
}

pub type Result<T = ()> = std::result::Result<T, Failure>;

#[derive(Debug, Default)]
pub struct MediaReport {
    pub media_root_not_visible: bool,
    pub broken_links: u64,
    pub missing_files: u64,
    pub recoverable: u64,
    pub truncated: u64,
    pub restore_failed: u64,
    pub refetch_failed: u64,
    pub recover_failed: u64,
    pub dimensions_fill_failed: u64,
}

impl MediaReport {
    pub fn failed(&self, repair: bool) -> bool {
        self.media_root_not_visible
            || if repair {
                self.restore_failed != 0
                    || self.refetch_failed != 0
                    || self.recover_failed != 0
                    || self.dimensions_fill_failed != 0
            } else {
                self.broken_links != 0
                    || self.missing_files != 0
                    || self.recoverable != 0
                    || self.truncated != 0
            }
    }
}

/// Implement the operations supported by the host. A missing operation
/// always fails. Handlers own connections, cleanup and report rendering.
#[allow(async_fn_in_trait)]
pub trait Handlers {
    /// Report its current stamp without creating or upgrading the database.
    async fn migration_status(&mut self, _env: &Environment) -> Result<String> {
        unavailable()
    }
    /// Upgrade the database selected by the supplied environment. Returns
    /// warnings for the operator, such as optional work a read-only archive
    /// could not take.
    async fn migrate(&mut self, _env: &Environment) -> Result<Vec<String>> {
        unavailable()
    }
    /// Re-sweep one chat text-only. Take the store of every configured
    /// account first, then reset the chat's cursor, run the shared media
    /// maintenance and run the backup with those accounts. Return `false`,
    /// after changing nothing, when the chat is not in the archive. A run
    /// refused because a store is held changes nothing, media included.
    async fn backfill_topics(&mut self, _ctx: Context<'_>, _chat_id: i64) -> Result<bool> {
        unavailable()
    }
    /// Called before a one-shot backup or scheduler starts. backfill-topics
    /// runs the same maintenance itself, after it holds the stores.
    async fn migrate_shared_media(&mut self, _ctx: Context<'_>) -> Result {
        unavailable()
    }
    async fn auth(&mut self, _ctx: Context<'_>, _qr: bool) -> Result {
        unavailable()
    }
    /// Build the native session of the selected account (the only one when
    /// `account` is `None`) from a Telethon file, which stays untouched.
    async fn import_telethon(
        &mut self,
        _ctx: Context<'_>,
        _from: String,
        _account: Option<usize>,
    ) -> Result {
        unavailable()
    }
    async fn backup(&mut self, _ctx: Context<'_>) -> Result {
        unavailable()
    }
    async fn schedule(&mut self, _ctx: Context<'_>) -> Result {
        unavailable()
    }
    async fn listener(&mut self, _ctx: Context<'_>) -> Result {
        unavailable()
    }
    async fn export(&mut self, _ctx: Context<'_>, _args: Export, _window: Window) -> Result {
        unavailable()
    }
    async fn export_chat(
        &mut self,
        _ctx: Context<'_>,
        _args: ExportChat,
        _window: Window,
        _html: Option<Html>,
    ) -> Result {
        unavailable()
    }
    async fn stats(&mut self, _ctx: Context<'_>) -> Result {
        unavailable()
    }
    /// Render the report and return whether the archive is healthy.
    async fn status(&mut self, _ctx: Context<'_>, _json: bool) -> Result<bool> {
        unavailable()
    }
    async fn check_media(
        &mut self,
        _ctx: Context<'_>,
        _repair: bool,
        _chat_id: Option<i64>,
    ) -> Result<MediaReport> {
        unavailable()
    }
    async fn list_chats(&mut self, _ctx: Context<'_>) -> Result {
        unavailable()
    }
    async fn import(&mut self, _ctx: Context<'_>, _args: Import) -> Result {
        unavailable()
    }
    async fn fill_gaps(&mut self, _ctx: Context<'_>, _chat_id: Option<i64>) -> Result {
        unavailable()
    }
    async fn merge(&mut self, _ctx: Context<'_>, _args: Merge) -> Result {
        unavailable()
    }
    async fn reclassify_round_videos(
        &mut self,
        _ctx: Context<'_>,
        _chat_id: Option<i64>,
        _dry_run: bool,
    ) -> Result {
        unavailable()
    }
    /// Render the report and return the flood wait in seconds, if interrupted.
    async fn backfill_details(
        &mut self,
        _ctx: Context<'_>,
        _chat_id: Option<i64>,
        _apply: bool,
    ) -> Result<Option<u64>> {
        unavailable()
    }
}

fn unavailable<T>() -> Result<T> {
    Err(Failure::failed("Command handler unavailable."))
}
