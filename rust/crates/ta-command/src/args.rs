use crate::{Integer, decimal};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use std::ffi::OsString;

const GUIDE: &str = "GETTING STARTED:

  telegram-archive auth                Authenticate (or use auth --qr)
  telegram-archive migrate             Create the schema or upgrade it after installation
  telegram-archive backup              Run one backup
  telegram-archive schedule            Run continuous scheduled backups
  telegram-archive list-chats          List archived chats
  telegram-archive stats               Show backup statistics
  telegram-archive status              Check archive health
  telegram-archive check-media         Check files before running with --repair
  telegram-archive export -o file.json
  telegram-archive export-chat --chat @name --format html --media photo,video
  telegram-archive import -p ./export
  telegram-archive import -p ./chat -c -1001234567890 --merge

LOCAL DEVELOPMENT:

  telegram-archive --data-dir ./data list-chats
  python -m telegram_archive --data-dir ./data backup

DOCKER USAGE:

  The image upgrades the database on startup and defaults to schedule.
  Run auth first with the same environment and data volume.";

#[derive(Parser)]
#[command(name = "telegram-archive", about = "Telegram Archive - Automated Telegram Backup", after_help = GUIDE)]
pub struct Cli {
    /// Base data directory (default /data). Sets BACKUP_PATH and SESSION_DIR.
    #[arg(long, value_name = "PATH")]
    pub data_dir: Option<String>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum AuthAction {
    /// Reuse a 9.x Telethon session file without logging in again
    #[command(
        long_about = "Reuse a 9.x Telethon session file without logging in again. Stop 9.x first. A 9.x that holds its session lock (.tg-archive.lock) is refused. For an older 9.x, a file that shows signs of a running or crashed 9.x is refused as a best-effort guard, but that guard cannot see every running 9.x. The file is only read, so 9.x can be started again after the import. Normal starts do this once by themselves when SESSION_DIR holds <SESSION_NAME>.session and no new session exists yet. Refuses to replace an existing session."
    )]
    ImportTelethon {
        /// Telethon session file, for example data/session/telegram_backup.session
        #[arg(long, value_name = "PATH")]
        from: String,
        /// Account number N of TG_ACCOUNT_<N>_*, required with several accounts
        #[arg(long, value_name = "N")]
        account: Option<usize>,
    },
}

// Do not derive Debug for arguments. A merge source can contain a database password.
#[derive(Subcommand)]
pub enum Command {
    /// Authenticate with Telegram interactively and save a session
    #[command(args_conflicts_with_subcommands = true)]
    Auth {
        /// Scan a QR code with a Telegram app that is already logged in
        #[arg(long)]
        qr: bool,
        #[command(subcommand)]
        action: Option<AuthAction>,
    },
    /// Run a one-time backup of all configured chats
    Backup,
    /// Run continuous backups according to SCHEDULE (default for Docker)
    Schedule,
    /// Export messages to JSON with optional filtering
    Export(Export),
    /// Export one chat as JSON or offline HTML pages in a ZIP
    #[command(
        long_about = "Export one chat as JSON or as offline HTML pages in a ZIP, as in the viewer. Media comes from BACKUP_PATH/media. Exit 2 for a refused argument or existing file, 1 for a missing chat or failed export."
    )]
    ExportChat(ExportChat),
    /// Show chat, message, media and storage statistics
    Stats,
    /// Report backup, listener, media and database health (exit 1 if unhealthy)
    Status {
        /// Print the status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Find missing, broken or truncated media and optionally repair it
    #[command(
        long_about = "Check downloaded media for missing files, broken links and incomplete downloads. With --repair, restore copies from disk, mark files for download again when safe, recover returned files and fill missing photo dimensions. Exit 1 for an invisible media folder, findings in a dry run or failed repairs."
    )]
    CheckMedia {
        /// Restore copies and mark remaining files to download again
        #[arg(long)]
        repair: bool,
        /// Only this chat (default every chat)
        #[arg(short = 'c', long, value_parser = integer)]
        chat_id: Option<Integer>,
    },
    /// List all backed up chats
    ListChats,
    /// Import a Telegram Desktop JSON or HTML chat export
    Import(Import),
    /// Detect and recover message gaps left by interrupted backups
    FillGaps {
        /// Only fill gaps for this chat
        #[arg(short = 'c', long, value_parser = integer)]
        chat_id: Option<Integer>,
        /// Minimum gap size to investigate (overrides GAP_THRESHOLD)
        #[arg(short, long, value_parser = integer)]
        threshold: Option<Integer>,
    },
    /// Reset one chat's cursor and re-sweep text only to restore forum topics
    BackfillTopics {
        /// Chat ID to backfill
        #[arg(short = 'c', long, value_parser = integer)]
        chat_id: Integer,
    },
    /// Create or upgrade the database schema to the newest migration
    Migrate {
        /// Print the current schema revision without starting a migration
        #[arg(long)]
        status: bool,
    },
    /// Merge another archive's accounts into this archive
    #[command(
        long_about = "Copy source accounts, chats, history, media and sync state under new account IDs. The source is read only. Viewer accounts, sessions, share tokens and push subscriptions are excluded. Stop both installs first."
    )]
    Merge(Merge),
    /// Ask Telegram which archived videos are round and correct their type
    ReclassifyRoundVideos {
        /// Only this chat (default every chat with videos)
        #[arg(short = 'c', long, value_parser = integer)]
        chat_id: Option<Integer>,
        /// Report changes without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Recover missing locations, contacts, polls and edit flags from Telegram
    BackfillDetails {
        /// Only this chat (default every chat)
        #[arg(short = 'c', long, value_parser = integer)]
        chat_id: Option<Integer>,
        /// Write changes (default dry run)
        #[arg(long)]
        apply: bool,
    },
    #[command(skip)]
    Listener,
    #[command(skip)]
    Config,
}

#[derive(Args)]
pub struct Export {
    /// Output JSON file path
    #[arg(short, long)]
    pub output: String,
    /// Filter by chat ID
    #[arg(short = 'c', long, value_parser = integer)]
    pub chat_id: Option<Integer>,
    /// Start date (YYYY-MM-DD)
    #[arg(short, long)]
    pub start_date: Option<String>,
    /// End date (YYYY-MM-DD)
    #[arg(short, long)]
    pub end_date: Option<String>,
    /// Include records changed at or after this ISO 8601 time (UTC without an offset)
    #[arg(long, value_name = "TIMESTAMP")]
    pub changed_since: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Json,
    Html,
}

#[derive(Args)]
pub struct ExportChat {
    /// Marked ID, viewer ref or @username. Use --chat=REF for a leading dash
    #[arg(long)]
    pub chat: String,
    /// Account holding the chat when multiple accounts match
    #[arg(long, value_name = "N", value_parser = integer)]
    pub account: Option<Integer>,
    /// Output format
    #[arg(long, value_enum, default_value = "json")]
    pub format: Format,
    /// HTML only. Comma-separated photo,video,voice,video_note,gif,sticker,file (default none)
    #[arg(long, value_name = "KINDS")]
    pub media: Option<String>,
    /// HTML only. Omit files over N MB (1 to 3900, default 50)
    #[arg(long, value_name = "N")]
    pub max_file_mb: Option<String>,
    /// HTML only. Show audio and video as file cards
    #[arg(long)]
    pub no_players: bool,
    /// Inclusive first day or instant (ISO 8601)
    #[arg(long = "from", value_name = "DATE")]
    pub from_date: Option<String>,
    /// Exclusive end instant or inclusive last day (ISO 8601)
    #[arg(long = "to", value_name = "DATE")]
    pub to_date: Option<String>,
    /// Include records changed at or after this ISO 8601 time (UTC without an offset)
    #[arg(long, value_name = "TIMESTAMP")]
    pub changed_since: Option<String>,
    /// Default <chat name>_export.json or .zip in the current directory. '-' streams JSON
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<String>,
    /// Replace an existing output file
    #[arg(long)]
    pub force: bool,
}

#[derive(Args)]
pub struct Import {
    /// Folder containing result.json or messages.html
    #[arg(short, long)]
    pub path: String,
    /// Marked chat ID (required for HTML)
    #[arg(short = 'c', long, value_parser = integer)]
    pub chat_id: Option<Integer>,
    /// Parse and validate without writing or copying media
    #[arg(long)]
    pub dry_run: bool,
    /// Only import messages and metadata
    #[arg(long)]
    pub skip_media: bool,
    /// Allow import into a chat that already has messages
    #[arg(long)]
    pub merge: bool,
}

#[derive(Args)]
pub struct Merge {
    /// Source SQLite file or database URL
    #[arg(long)]
    pub source: String,
    /// Media directory (default 'media' beside a SQLite source file)
    #[arg(long, value_name = "DIR")]
    pub source_media: Option<String>,
    /// Select one source account by label or ID (default all)
    #[arg(long, value_name = "LABEL_OR_ID")]
    pub account: Option<String>,
    /// Add placeholders for missing parent chats, messages, folders or users
    #[arg(long)]
    pub add_missing_parents: bool,
    /// Show row counts and media size without writing
    #[arg(long)]
    pub dry_run: bool,
}

fn integer(text: &str) -> Result<Integer, &'static str> {
    // As int(), accept Unicode decimal digits and count them after mapping.
    let text: String = text.trim().chars().map(decimal::ascii).collect();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(&text);
    if digits.bytes().filter(u8::is_ascii_digit).count() > 4300 {
        return Err("integer exceeds 4300 digits");
    }
    if digits
        .split('_')
        .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("invalid int value");
    }
    text.replace('_', "")
        .parse()
        .map_err(|_| "invalid int value")
}

fn settings(command: clap::Command) -> clap::Command {
    command
        .args_override_self(true)
        .infer_long_args(true)
        .disable_help_subcommand(true)
        .color(clap::ColorChoice::Never)
        .help_template("usage: {usage}\n\n{about}\n\n{all-args}{after-help}")
}

pub(crate) fn parser(export_only: bool) -> clap::Command {
    let root = if export_only {
        let mut root = clap::Command::new("export_backup.py")
            .about("Export Telegram backup data for recovery");
        let cli = Cli::command();
        for name in ["export", "list-chats", "stats"] {
            root = root.subcommand(cli.find_subcommand(name).unwrap().clone());
        }
        root
    } else {
        Cli::command()
    };
    settings(root).mut_subcommands(settings)
}

/// Parse the arguments following the program name, without startup side effects.
/// Help is returned as a clap display request with exit code zero.
pub fn parse(args: impl IntoIterator<Item = impl Into<OsString>>) -> Result<Cli, clap::Error> {
    parse_with(false, args)
}

pub(crate) fn parse_with(
    export_only: bool,
    args: impl IntoIterator<Item = impl Into<OsString>>,
) -> Result<Cli, clap::Error> {
    let mut root = parser(export_only);
    let program = OsString::from(root.get_name());
    let args = normalize(&mut root, args.into_iter().map(Into::into).collect())?;
    let matches = root.try_get_matches_from(std::iter::once(program).chain(args))?;
    if export_only {
        Ok(Cli {
            data_dir: None,
            command: matches
                .subcommand()
                .map(|_| Command::from_arg_matches(&matches))
                .transpose()?,
        })
    } else {
        Cli::from_arg_matches(&matches)
    }
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "-h" | "--h" | "--he" | "--hel" | "--help")
}

fn matching_option<'a>(cmd: &'a clap::Command, word: &str) -> Option<&'a clap::Arg> {
    let key = word.split_once('=').map_or(word, |(key, _)| key);
    if let Some(long) = key.strip_prefix("--") {
        // Prefer an exact match even when it is also a prefix (--source).
        return cmd
            .get_arguments()
            .filter(|arg| arg.get_long().is_some_and(|name| name.starts_with(long)))
            .min_by_key(|arg| arg.get_long() != Some(long));
    }
    let short = key.strip_prefix('-')?.chars().next()?;
    cmd.get_arguments()
        .find(|arg| arg.get_short() == Some(short))
}

// argparse treats a value starting with -[.]digit as positional even when
// it has separators or a nonnumeric suffix. Its \d is any Unicode decimal.
fn looks_like_option(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('-') else {
        return false;
    };
    let numeric = rest
        .strip_prefix('.')
        .unwrap_or(rest)
        .starts_with(|c: char| decimal::ascii(c).is_ascii_digit());
    !rest.is_empty() && !numeric && !value.contains(' ')
}

// Attach separate values to their options. Clap still checks ambiguity,
// parses values and enforces required options.
fn normalize(root: &mut clap::Command, args: Vec<OsString>) -> Result<Vec<OsString>, clap::Error> {
    let help = args.iter().any(|a| a.to_str().is_some_and(is_help));
    let mut subcommand: Option<&clap::Command> = None;
    let mut result = Vec::with_capacity(args.len());
    let mut tokens = args.into_iter().peekable();
    while let Some(mut token) = tokens.next() {
        let word = token.to_str().unwrap_or_default();
        if is_help(word) {
            result.push(token);
            break;
        }
        if word == "--" {
            if subcommand.is_none()
                && tokens
                    .peek()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| root.find_subcommand(s).is_some())
            {
                continue;
            }
            return Err(root.error(
                clap::error::ErrorKind::UnknownArgument,
                "unrecognized arguments: --",
            ));
        }
        // Descend into nested subcommands too (auth import-telethon).
        if let Some(sub) = subcommand.unwrap_or(&*root).find_subcommand(word) {
            subcommand = Some(sub);
        } else if let Some(arg) = matching_option(subcommand.unwrap_or(root), word) {
            let separate = !word.contains('=') && (word.starts_with("--") || word.len() == 2);
            if separate
                && arg.get_action().takes_values()
                && let Some(value) = tokens.peek().and_then(|s| s.to_str())
            {
                if looks_like_option(value) {
                    // Let clap diagnose a missing value before any later help.
                    result.push(token);
                    result.extend(tokens);
                    break;
                }
                token.push("=");
                token.push(tokens.next().unwrap());
            }
        } else if help && (word.starts_with('-') || subcommand.is_some()) {
            // argparse checks leftover arguments only after processing help.
            continue;
        }
        result.push(token);
    }
    Ok(result)
}
