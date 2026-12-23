//! Typed Archive-TG CLI. Call [run] with the launcher or module name,
//! arguments **after** that name, an [Environment] and the host's [Handlers].
//! Use [parse] for side-effect-free unified argument parsing.
#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stdout, clippy::print_stderr))]

mod args;
use ta_config::decimal;
mod environment;
mod export;
mod handlers;
mod help;

pub use args::{AuthAction, Cli, Command, Export, ExportChat, Format, Import, Merge, parse};
pub use environment::{Environment, data_dir_paths};
pub use export::{Html, Window};
pub use handlers::{Context, Failure, Handlers, MediaReport, Result as HandlerResult};
/// As in argparse, numeric options are independent of database column widths.
pub use num_bigint::BigInt as Integer;

use clap::error::ErrorKind;
use std::{
    ffi::OsString,
    io::{self, Write},
};
use ta_config::{ChatType, Config, ConfigError, LogLevel};

const DEPRECATED: &str = "Note: the 'src' module name is deprecated and will keep working for now. Use 'python -m telegram_archive' or 'telegram_archive.web.main:app' instead.";

/// Run the installed command, a package module or its legacy src alias.
/// Returns 0 for success/help, 1 for an operational failure and 2 for
/// syntax errors or refused single-chat exports.
///
/// Only a failed write to `out`, the command's result, is an error. `err`
/// takes diagnostics, which are best effort here and in every handler.
pub async fn run(
    entry: &str,
    args: impl IntoIterator<Item = impl Into<OsString>>,
    mut env: Environment,
    handlers: &mut impl Handlers,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let err = &mut BestEffort(err);
    // The name of the log, for a command that 9.x ends with an ERROR line.
    let mut log = None;
    let result = match startup(entry, args, &mut env, out, err) {
        Ok(Some(cmd)) => {
            log = match &cmd {
                Command::Schedule => Some("telegram_archive.scheduler"),
                Command::Listener => Some("telegram_archive.listener"),
                Command::Auth { action: None, .. } => Some("telegram_archive.setup_auth"),
                _ if entry.ends_with(".export_backup") => Some("telegram_archive.export_backup"),
                _ => None,
            };
            let diagnostic = cmd.diagnostic();
            let result = dispatch(cmd, &env, handlers, out, err).await;
            match (diagnostic, result) {
                (Some(format), Err(Failure::Failed(message))) => {
                    Err(Failure::Failed(format.operation(message)))
                }
                (_, result) => result,
            }
        }
        Ok(None) => return 0,
        Err(failure) => Err(failure),
    };
    let (code, message) = match result {
        Ok(()) => return 0,
        Err(Failure::Reported) => return 1,
        Err(Failure::Closed) => return ta_say::CLOSED,
        Err(Failure::Failed(message)) => (1, message),
        Err(Failure::Refused(message)) => (2, message),
    };
    let _ = match log {
        Some(name) if code == 1 => {
            let text = format_args!("{message}");
            ta_say::log_line_to(err, ta_say::Level::Error, name, text)
        }
        _ => writeln!(err, "{message}"),
    };
    code
}

/// A diagnostic stream whose failed writes lose their text and nothing else, so
/// that no `?` on a diagnostic can end a command.
struct BestEffort<'a>(&'a mut dyn Write);

impl Write for BestEffort<'_> {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        let _ = self.0.write_all(text);
        Ok(text.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        let _ = self.0.flush();
        Ok(())
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        if ta_say::closed(&error) {
            return Self::Closed;
        }
        Self::Failed(format!("I/O error ({})", error.kind()))
    }
}

fn startup(
    entry: &str,
    args: impl IntoIterator<Item = impl Into<OsString>>,
    env: &mut Environment,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> HandlerResult<Option<Command>> {
    let (package, module) = entry.split_once('.').unwrap_or((entry, ""));
    let unknown = || Failure::Refused("Unknown entry point".into());
    match package {
        "src" => writeln!(err, "{DEPRECATED}")?,
        "telegram_archive" => (),
        "archive-tg" | "telegram-archive" if module.is_empty() => (),
        _ => return Err(unknown()),
    }
    // These modules invoke main directly and do not parse argv.
    let mut data_dir = None;
    let command = match module {
        "setup_auth" => Ok(Some(Command::Auth {
            qr: false,
            action: None,
        })),
        "telegram_backup" => Ok(Some(Command::Backup)),
        "scheduler" => Ok(Some(Command::Schedule)),
        "listener" => Ok(Some(Command::Listener)),
        "config" => Ok(Some(Command::Config)),
        "" | "__main__" | "export_backup" => {
            match args::parse_with(module == "export_backup", args) {
                Ok(parsed) => {
                    data_dir = parsed.data_dir.filter(|p| !p.is_empty());
                    Ok(parsed.command)
                }
                Err(e) if e.error.kind() == ErrorKind::DisplayHelp => {
                    write!(out, "{}", e.message)?;
                    return Ok(None);
                }
                Err(e) => Err(Failure::Refused(e.message)),
            }
        }
        _ => return Err(unknown()),
    };
    // Complete the settings and report their warnings before anything stops
    // the command, a usage error included. As in 9.x, the folders of
    // --data-dir exist before the search for .env, which can start in them.
    let folders = data_dir
        .map(|path| env.data_dir(&path))
        .transpose()
        .map_err(|(dir, error)| {
            Failure::Failed(format!(
                "Cannot create --data-dir {}: {}. Choose a writable directory.",
                dir.display(),
                error.kind()
            ))
        });
    let loaded = match &command {
        Ok(None) => Ok(()),
        _ => env.load_defaults(err),
    };
    // 9.x logs some of these warnings, so they have its form and LOG_LEVEL here.
    let logged = Config::from_map(env.values()).map_or_else(|_| vec![], |c| c.warnings);
    for warning in env.warnings(&command) {
        if logged.contains(&warning.as_str()) {
            ta_say::say_to!(err, Warn, "config", "{warning}")?;
        } else {
            writeln!(err, "warning: {warning}")?;
        }
    }
    let command = command?;
    folders?;
    let Some(command) = command else {
        let help = args::parser(module == "export_backup").render_help();
        write!(out, "{help}")?;
        return Ok(None);
    };
    loaded?;
    // backfill-topics narrows the settings for its cursor reset and for the
    // backup that follows it.
    if let Command::BackfillTopics { chat_id } = &command {
        env.topics(chat_id.to_string());
    }
    Ok(Some(command))
}

/// Checked conversion for handlers using signed 64-bit database IDs.
/// Never turn an out-of-range filter into an unfiltered operation.
pub fn optional_id(id: Option<&Integer>) -> HandlerResult<Option<i64>> {
    id.map(narrow).transpose()
}

fn narrow(value: &Integer) -> HandlerResult<i64> {
    i64::try_from(value).map_err(|_| Failure::failed("Integer outside the supported 64-bit range."))
}

/// One policy for settings validation, container migration and execution.
#[derive(Clone, Copy)]
enum Diagnostic {
    Detail(&'static str),
    TypeOnly(&'static str),
    Merge,
}

impl Diagnostic {
    fn render(self, detail: &str, kind: &str) -> String {
        match self {
            Self::Detail(prefix) => format!("{prefix} {detail}"),
            Self::TypeOnly(prefix) => format!("{prefix} {kind}"),
            Self::Merge => {
                format!("Merge failed: {kind}. Nothing was committed to the target database.")
            }
        }
    }

    fn operation(self, message: String) -> String {
        // Explicit refusals, typed failures and command summaries already
        // have their final text. A lost commit acknowledgement is one of them,
        // and so is a merge that is done but could not write its report.
        let complete = match self {
            Self::Detail(prefix) | Self::TypeOnly(prefix) => message.starts_with(prefix),
            Self::Merge => ["Merge refused:", "Merge failed:", "Merge report failed:"]
                .iter()
                .any(|prefix| message.starts_with(prefix)),
        };
        if complete
            || matches!(
                message.as_str(),
                "Chat not found." | "Gap-fill failed for all configured accounts."
            )
        {
            return message;
        }
        let kind = if message.starts_with("Database error:") {
            "DatabaseError"
        } else if message.starts_with("I/O error") {
            "OSError"
        } else if message.starts_with("Invalid ") {
            "ValueError"
        } else {
            "RuntimeError"
        };
        self.render(&message, kind)
    }
}

impl Command {
    fn diagnostic(&self) -> Option<Diagnostic> {
        use Diagnostic::{Detail, TypeOnly};
        Some(match self {
            Self::Export(_) => Detail("Export failed:"),
            Self::ExportChat(_) => TypeOnly("Export failed:"),
            Self::Stats => Detail("Stats failed:"),
            Self::Status { .. } => Detail("Status failed:"),
            Self::CheckMedia { .. } => TypeOnly("Media check failed:"),
            Self::ListChats => Detail("List chats failed:"),
            Self::Import(_) => Detail("Import failed:"),
            Self::Merge(_) => Diagnostic::Merge,
            Self::FillGaps { .. } => Detail("Gap-fill failed:"),
            Self::BackfillTopics { .. } => Detail("Topic backfill failed:"),
            Self::ReclassifyRoundVideos { .. } => Detail("Reclassification failed:"),
            Self::BackfillDetails { .. } => TypeOnly("Details backfill failed:"),
            _ => return None,
        })
    }

    /// Report invalid settings before a command has an installed environment.
    pub fn settings_failure(&self, error: &str) -> String {
        self.diagnostic()
            .unwrap_or(Diagnostic::Detail("error:"))
            .render(error, "ValueError")
    }
}

fn config_failure(cmd: &Command, error: ConfigError) -> Failure {
    let diagnostic = cmd
        .diagnostic()
        .unwrap_or(Diagnostic::Detail("Configuration error:"));
    let kind = if matches!(error, ConfigError::Invalid { .. }) {
        "ValueError"
    } else {
        "ConfigError"
    };
    Failure::Failed(diagnostic.render(&config_message(&error), kind))
}

fn config_message(error: &ConfigError) -> String {
    if matches!(error, ConfigError::Invalid { name, .. } if name == "TELEGRAM_API_ID") {
        return "TELEGRAM_API_ID must be the numeric API ID from https://my.telegram.org/apps (it looks like a placeholder or typo is still in place)".into();
    }
    error.to_string()
}

fn diagnostics(config: &Config, cmd: &Command, err: &mut dyn Write) -> io::Result<()> {
    match cmd {
        Command::Merge(_) => (),
        Command::Config if config.log_level > LogLevel::Info => (),
        Command::Config => {
            ta_say::say_to!(err, Info, "config", "Configuration test successful")?;
            match config.api_id {
                Some(id) => ta_say::say_to!(err, Info, "config", "API ID: {id}")?,
                None => ta_say::say_to!(err, Info, "config", "API ID: None")?,
            }
            ta_say::say_to!(
                err,
                Info,
                "config",
                "Phone configured: {}",
                if config.phone.as_ref().is_some_and(|v| !v.is_empty()) {
                    "True"
                } else {
                    "False"
                }
            )?;
            ta_say::say_to!(
                err,
                Info,
                "config",
                "Schedule: {}",
                config.listener.schedule
            )?;
            let types = config
                .filters
                .chat_types
                .iter()
                .map(|kind| match kind {
                    ChatType::Private => "'private'",
                    ChatType::Groups => "'groups'",
                    ChatType::Channels => "'channels'",
                    ChatType::Bots => "'bots'",
                })
                .collect::<Vec<_>>();
            ta_say::say_to!(err, Info, "config", "Chat types: [{}]", types.join(", "))?;
        }
        _ => {
            let mut lines = config.summary();
            if matches!(cmd, Command::Schedule | Command::Listener) {
                lines.extend(config.listener_summary());
            }
            for (level, line) in lines {
                if level < config.log_level {
                    continue;
                }
                if level == LogLevel::Warning {
                    ta_say::say_to!(err, Warn, "config", "{line}")?;
                } else {
                    ta_say::say_to!(err, Info, "config", "{line}")?;
                }
            }
        }
    }
    Ok(())
}

async fn dispatch(
    cmd: Command,
    env: &Environment,
    handlers: &mut impl Handlers,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> HandlerResult {
    // Startup has resolved the final --data-dir and loaded dotenv. Migrate
    // this same target before any DB access.
    match cmd {
        Command::Migrate { status: true } => {
            writeln!(out, "{}", handlers.migration_status(env).await?)?;
            return Ok(());
        }
        Command::Migrate { status: false } => {
            for warning in handlers.migrate(env).await? {
                ta_say::say_to!(err, Warn, "db.base", "{warning}")?;
            }
            writeln!(out, "Database schema is up to date.")?;
            return Ok(());
        }
        _ => (),
    }
    // As 9.14.2's entrypoint does (scripts/entrypoint.sh:17-23, :378-382),
    // the launcher migrates before every command but sign-in, reads included.
    // A fresh volume is then created at head with alembic_version written,
    // so 9.x can open it after a rollback.
    if env.get("TA_CONTAINER_MIGRATE") == Some("1")
        && !matches!(cmd, Command::Auth { .. } | Command::Config)
    {
        // The command that follows names the database. This keeps the migration
        // from printing the same line first.
        let quiet = env
            .values()
            .clone()
            .into_iter()
            .chain([("LOG_LEVEL".to_owned(), "WARNING".to_owned())]);
        for warning in handlers.migrate(&Environment::from_map(quiet)).await? {
            ta_say::say_to!(err, Warn, "db.base", "{warning}")?;
        }
        writeln!(err, "Database schema is up to date.")?;
    }
    let topic = match &cmd {
        Command::BackfillTopics { chat_id } => Some(narrow(chat_id)?),
        _ => None,
    };
    let mut config = match Config::from_map(env.values()) {
        Ok(config) => config,
        Err(e @ ConfigError::Invalid { .. }) if matches!(cmd, Command::Config) => {
            writeln!(out, "Configuration error: {}", config_message(&e))?;
            return Ok(());
        }
        Err(e) => return Err(config_failure(&cmd, e)),
    };
    config
        .ensure_directories()
        .map_err(|e| config_failure(&cmd, e))?;
    if let Command::FillGaps {
        threshold: Some(value),
        ..
    } = &cmd
    {
        config.gap_threshold = narrow(value)?;
    }
    if matches!(
        cmd,
        Command::Auth { .. }
            | Command::Backup
            | Command::BackfillTopics { .. }
            | Command::Schedule
            | Command::Listener
            | Command::FillGaps { .. }
            | Command::ReclassifyRoundVideos { .. }
            | Command::BackfillDetails { .. }
    ) {
        config
            .validate_credentials()
            .map_err(|e| config_failure(&cmd, e))?;
    }
    diagnostics(&config, &cmd, err)?;
    // backfill-topics runs this inside its handler, once every store is held
    // and the chat is known, so a refused run leaves the media untouched.
    if matches!(cmd, Command::Backup | Command::Schedule) {
        handlers
            .migrate_shared_media(Context {
                config: &config,
                env,
                out,
                err,
            })
            .await?;
    }
    if let Some(chat_id) = topic {
        // The handler takes every account's store before it resets the
        // cursor, so a run refused here or beside another process changes
        // nothing.
        let ctx = Context {
            config: &config,
            env,
            out: &mut *out,
            err,
        };
        if !handlers.backfill_topics(ctx, chat_id).await? {
            writeln!(out, "Chat not found.")?;
            return Err(Failure::Reported);
        }
        return Ok(());
    }
    let ctx = Context {
        config: &config,
        env,
        out,
        err,
    };
    match cmd {
        Command::Config => Ok(()),
        Command::Auth {
            action: Some(AuthAction::ImportTelethon { from, account }),
            ..
        } => handlers.import_telethon(ctx, from, account).await,
        Command::Auth { qr, action: None } => handlers.auth(ctx, qr).await,
        Command::Backup => handlers.backup(ctx).await,
        Command::Schedule => handlers.schedule(ctx).await,
        Command::Listener => handlers.listener(ctx).await,
        Command::Stats => handlers.stats(ctx).await,
        Command::Status { json } => {
            if !handlers.status(ctx, json).await? {
                return Err(Failure::Reported);
            }
            Ok(())
        }
        Command::CheckMedia { repair, chat_id } => {
            if handlers
                .check_media(ctx, repair, optional_id(chat_id.as_ref())?)
                .await?
                .failed(repair)
            {
                return Err(Failure::Reported);
            }
            Ok(())
        }
        Command::ListChats => handlers.list_chats(ctx).await,
        Command::Import(args) => handlers.import(ctx, args).await,
        Command::Merge(args) => handlers.merge(ctx, args).await,
        Command::FillGaps { chat_id, .. } => {
            handlers
                .fill_gaps(ctx, optional_id(chat_id.as_ref())?)
                .await
        }
        Command::ReclassifyRoundVideos { chat_id, dry_run } => {
            handlers
                .reclassify_round_videos(ctx, optional_id(chat_id.as_ref())?, dry_run)
                .await
        }
        Command::BackfillDetails { chat_id, apply } => {
            if handlers
                .backfill_details(ctx, optional_id(chat_id.as_ref())?, apply)
                .await?
                .unwrap_or_default()
                > 0
            {
                return Err(Failure::Reported);
            }
            Ok(())
        }
        Command::Export(args) => {
            let window = args.window()?;
            handlers.export(ctx, args, window).await
        }
        Command::ExportChat(args) => {
            let html = args.html()?;
            let window = args.window()?;
            if html.is_some() && args.output.as_deref() == Some("-") {
                return Err(Failure::Refused("Export refused: --output - writes JSON only; give a file name for --format html".into()));
            }
            handlers.export_chat(ctx, args, window, html).await
        }
        Command::Migrate { .. } => unreachable!("handled before configuration"),
        Command::BackfillTopics { .. } => unreachable!("handled before this match"),
    }
}
