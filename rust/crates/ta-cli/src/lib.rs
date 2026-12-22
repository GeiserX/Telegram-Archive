// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stdout, clippy::print_stderr))]

mod export;
mod gaps;
mod media;
mod runtime;
mod status;
mod storage;

pub use runtime::backup_account;

use chrono::{Duration, Utc};
use std::{env, ffi::OsString, io, process::ExitCode};
use storage::{Target, db_error, with_db};
use ta_command::{
    Context, Environment, Failure, HandlerResult, Handlers, Import, Merge, optional_id,
};
use ta_schedule::{
    runtime::{DEFAULT_HEARTBEAT_FILE, write_heartbeat},
    status::heartbeat_file_fresh,
};

struct Commands;

impl Handlers for Commands {
    async fn migration_status(&mut self, env: &Environment) -> HandlerResult<String> {
        let url = Target::resolve(env)?.database_url().map_err(db_error)?;
        let status = ta_db::read_migration_status(&url).await.map_err(db_error)?;
        let pending = status.pending_indexes;
        if !pending.is_empty() {
            let noun = if pending.len() == 1 {
                "index"
            } else {
                "indexes"
            };
            ta_say::err!("{} {noun} pending: {}", pending.len(), pending.join(", "));
        }
        Ok(match status.revision {
            Some(current) if current == ta_db::HEAD => format!("{current} (head)"),
            Some(current) => current,
            None => "unstamped".to_owned(),
        })
    }

    async fn migrate(&mut self, env: &Environment) -> HandlerResult<Vec<String>> {
        // migrate runs with the backup's settings against the same database,
        // so it publishes the identity marker as the backup does. Otherwise a
        // viewer started before the first backup cannot verify the database.
        let root = ta_config::backup_path(env.get("BACKUP_PATH"))
            .map_err(|_| Failure::failed("Invalid BACKUP_PATH."))?;
        // The container launcher migrates before the scheduler writes its
        // heartbeat, and the image's health check reads only that file. Keep
        // it fresh while SQLite works or PostgreSQL builds its concurrent
        // index, so a long first-start migration stays healthy.
        let target = Target::resolve(env)?;
        let container_migrate = env.get("TA_CONTAINER_MIGRATE") == Some("1");
        let existed = match &target {
            Target::File(path) => path.is_file(),
            Target::Url(_) => true,
        };
        let beat = container_migrate.then(|| migrate_heartbeat(heartbeat(env).to_owned()));
        with_db(env, async |db| {
            let migrated = match beat {
                Some(beat) => db.migrate_report_with_progress(beat).await,
                None => db.migrate_report().await,
            }
            .map_err(db_error)?;
            // `migrate` returns before the root is created. A failure here
            // leaves the migration's result unchanged.
            let _ = std::fs::create_dir_all(&root);
            if db.record_migrated_database(&root).await.is_err() {
                ta_say::err!("warning: Cannot record the backup database identity for the viewer.");
            }
            if container_migrate
                && !existed
                && let Target::File(path) = &target
            {
                ta_say::err!("Created a new, empty archive at {}.", path.display());
            }
            Ok(migrated.warning().into_iter().collect())
        })
        .await
    }

    async fn backfill_topics(&mut self, ctx: Context<'_>, chat_id: i64) -> HandlerResult<bool> {
        runtime::backfill_topics(ctx, chat_id).await
    }

    async fn migrate_shared_media(&mut self, ctx: Context<'_>) -> HandlerResult {
        media::maintenance(ctx).await
    }

    async fn reclassify_round_videos(
        &mut self,
        ctx: Context<'_>,
        chat_id: Option<i64>,
        dry_run: bool,
    ) -> HandlerResult {
        media::reclassify_round_videos(ctx, chat_id, dry_run).await
    }

    async fn backfill_details(
        &mut self,
        ctx: Context<'_>,
        chat_id: Option<i64>,
        apply: bool,
    ) -> HandlerResult<Option<u64>> {
        media::backfill_details(ctx, chat_id, apply).await
    }

    async fn check_media(
        &mut self,
        ctx: Context<'_>,
        repair: bool,
        chat_id: Option<i64>,
    ) -> HandlerResult<ta_command::MediaReport> {
        media::check(ctx, repair, chat_id).await
    }

    async fn import_telethon(
        &mut self,
        ctx: Context<'_>,
        from: String,
        account: Option<usize>,
    ) -> HandlerResult {
        runtime::import_telethon(ctx, from, account).await
    }

    async fn auth(&mut self, ctx: Context<'_>, qr: bool) -> HandlerResult {
        runtime::auth(ctx, qr).await
    }

    async fn backup(&mut self, ctx: Context<'_>) -> HandlerResult {
        runtime::backup(ctx).await
    }

    async fn fill_gaps(&mut self, ctx: Context<'_>, chat_id: Option<i64>) -> HandlerResult {
        gaps::run(ctx, chat_id).await
    }

    async fn export(
        &mut self,
        ctx: Context<'_>,
        args: ta_command::Export,
        _window: ta_command::Window,
    ) -> HandlerResult {
        export::backup(ctx, args).await
    }
    async fn export_chat(
        &mut self,
        ctx: Context<'_>,
        args: ta_command::ExportChat,
        _window: ta_command::Window,
        _html: Option<ta_command::Html>,
    ) -> HandlerResult {
        export::chat(ctx, args).await
    }

    async fn listener(&mut self, ctx: Context<'_>) -> HandlerResult {
        runtime::standalone(ctx).await
    }

    async fn schedule(&mut self, ctx: Context<'_>) -> HandlerResult {
        runtime::schedule(ctx).await
    }

    async fn status(&mut self, ctx: Context<'_>, json: bool) -> HandlerResult<bool> {
        status::status(ctx, json).await
    }

    async fn stats(&mut self, ctx: Context<'_>) -> HandlerResult {
        status::stats(ctx).await
    }

    async fn list_chats(&mut self, ctx: Context<'_>) -> HandlerResult {
        status::chats(ctx).await
    }

    async fn merge(&mut self, ctx: Context<'_>, args: Merge) -> HandlerResult {
        let options = ta_merge::MergeOptions {
            source: args.source,
            source_media: args.source_media.map(Into::into),
            account: args.account,
            add_missing_parents: args.add_missing_parents,
            dry_run: args.dry_run,
            target_url: Target::resolve(ctx.env)?.merge_location()?,
            target_media: ctx.config.media_path.clone(),
        };
        let report = ta_merge::merge_archives(&options)
            .await
            .map_err(|e| match e {
                ta_merge::MergeError::Refused(reason) => {
                    Failure::Failed(format!("Merge refused: {reason}"))
                }
                _ => Failure::Failed(format!("Merge failed: {e}.")),
            })?;
        for line in ta_merge::format_report(&report) {
            writeln!(ctx.out, "{line}")?;
        }
        Ok(())
    }

    async fn import(&mut self, ctx: Context<'_>, args: Import) -> HandlerResult {
        let options = ta_import_store::Options {
            chat_id_override: optional_id(args.chat_id.as_ref())?,
            merge: args.merge,
            skip_media: args.skip_media,
            dry_run: args.dry_run,
            max_filename_bytes: ctx
                .config
                .media
                .max_filename_bytes
                .try_into()
                .map_err(|_| Failure::failed("Invalid filename length."))?,
            ..Default::default()
        };
        let summary = with_db(ctx.env, async |db| {
            ta_import_store::import(db, args.path.as_ref(), &ctx.config.media_path, &options)
                .await
                .map_err(|e| match e {
                    ta_import::Error::Io(_) | ta_import::Error::Storage(_) => {
                        Failure::failed("Import failed while reading or storing the export.")
                    }
                    _ => Failure::Failed(format!("Import failed: {e}")),
                })
        })
        .await?;
        // A missing or unreadable HTML page must never pass silently.
        for warning in &summary.warnings {
            writeln!(ctx.err, "warning: {warning}")?;
        }
        let prefix = if args.dry_run { "[DRY RUN] " } else { "" };
        writeln!(ctx.out, "\n{prefix}Import complete:")?;
        writeln!(ctx.out, "  Chats: {}", summary.chats_imported)?;
        writeln!(ctx.out, "  Messages: {}", summary.total_messages)?;
        writeln!(ctx.out, "  Media files: {}", summary.total_media)?;
        for detail in summary.details {
            writeln!(
                ctx.out,
                "  - {} (ID {}): {} messages, {} media",
                detail.chat_name.as_deref().unwrap_or("None"),
                detail.chat_id,
                detail.messages,
                detail.media,
            )?;
        }
        Ok(())
    }
}

fn heartbeat(env: &Environment) -> &str {
    env.get("HEARTBEAT_FILE").unwrap_or(DEFAULT_HEARTBEAT_FILE)
}

/// Well inside the health check's default 180 s heartbeat age.
const MIGRATE_HEARTBEAT_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// Rewrite the heartbeat file at most every [MIGRATE_HEARTBEAT_EVERY].
fn migrate_heartbeat(path: String) -> impl FnMut() + Send + 'static {
    let mut last: Option<std::time::Instant> = None;
    move || {
        if last.is_none_or(|at| at.elapsed() >= MIGRATE_HEARTBEAT_EVERY) {
            last = Some(std::time::Instant::now());
            // The heartbeat is advisory. A failed write must not fail the
            // migration; the health check then reports the stale file.
            let _ = write_heartbeat(&path, Utc::now().timestamp());
        }
    }
}

// Liveness must work even when the archive or configuration is unavailable.
// Like the container probe, use only process settings and the file's mtime.
fn check_health(env: &Environment, args: &[OsString]) -> u8 {
    if matches!(args, [opt] if opt == "-h" || opt == "--help") {
        return ta_say::status(ta_say::out!(
            "usage: archive-tg check-health\nCheck the scheduler heartbeat file."
        ));
    }
    if !args.is_empty() {
        ta_say::err!("usage: archive-tg check-health");
        return 2;
    }
    let Some(age) = env
        .get("HEARTBEAT_MAX_AGE_SECONDS")
        .unwrap_or("180")
        .trim()
        .parse()
        .ok()
        .and_then(Duration::try_seconds)
        .filter(|age| *age > Duration::zero())
    else {
        ta_say::err!("Invalid HEARTBEAT_MAX_AGE_SECONDS.");
        return 1;
    };
    u8::from(!heartbeat_file_fresh(heartbeat(env), Utc::now(), age))
}

/// Recognize a legacy command after the same leading options in both
/// the configuration loader and the command dispatcher: its position, its
/// name and those options. An alias can itself be an option value.
pub fn legacy_command(args: &[OsString]) -> Option<(usize, &'static str, ta_command::Cli)> {
    args.iter().enumerate().find_map(|(i, arg)| {
        let name = ["check-health", "run", "scheduler"]
            .into_iter()
            .find(|name| arg == name)?;
        let prefix = &args[..i];
        let prefix = prefix
            .strip_suffix(&[OsString::from("--")])
            .unwrap_or(prefix);
        let options = ta_command::parse(prefix).ok()?;
        options.command.is_none().then_some((i, name, options))
    })
}

/// Rename the legacy run and scheduler commands to backup and schedule, so
/// the settings loader sees the --data-dir the dispatcher applies.
pub fn native_args(mut args: Vec<OsString>) -> Vec<OsString> {
    if let Some((i, name @ ("run" | "scheduler"), _)) = legacy_command(&args) {
        args[i] = if name == "run" { "backup" } else { "schedule" }.into();
    }
    args
}

/// The 9.x module entry point this process was started as, such as
/// `telegram_archive.listener`, or `None` for the plain executable.
pub fn entry_point() -> Option<String> {
    let argv0 = env::args_os().next()?;
    std::path::Path::new(&argv0)
        .file_name()
        .and_then(|v| v.to_str())
        .filter(|v| v.starts_with("telegram_archive.") || v.starts_with("src."))
        .map(str::to_owned)
}

/// Execute the native command selected by this process's argument vector.
pub async fn run(mut env: Environment, args: Vec<OsString>) -> ExitCode {
    // Validate the prefix with the real parser, without applying --data-dir
    // or loading dotenv for a probe.
    if let Some((i, "check-health", _)) = legacy_command(&args) {
        return check_health(&env, &args[i + 1..]).into();
    }
    let args = native_args(args);
    let entry = entry_point();
    let code = ta_command::run(
        entry.as_deref().unwrap_or("archive-tg"),
        args,
        &mut env,
        &mut Commands,
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .await;
    code.into()
}
