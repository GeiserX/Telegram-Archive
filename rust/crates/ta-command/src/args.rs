use crate::{Integer, decimal, help};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use std::ffi::OsString;

#[derive(Parser)]
#[command(name = "archive-tg", about = "Archive-TG - Automated Telegram Backup")]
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

fn settings(command: clap::Command, export_only: bool) -> clap::Command {
    let text = help::text(export_only, command.get_name());
    command
        .args_override_self(true)
        .infer_long_args(true)
        .disable_help_subcommand(true)
        .color(clap::ColorChoice::Never)
        .override_help(text)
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
    settings(root, export_only).mut_subcommands(|cmd| settings(cmd, export_only))
}

/// Parse the arguments following the program name, without startup side effects.
/// Help is returned as a clap display request with exit code zero.
pub fn parse(args: impl IntoIterator<Item = impl Into<OsString>>) -> Result<Cli, clap::Error> {
    parse_with(false, args).map_err(|failure| failure.error)
}

// Keep the public clap error (including its kind and typed context) separate
// from the argparse diagnostic written by the executable.
pub(crate) struct ParseFailure {
    pub error: clap::Error,
    pub message: String,
}

impl From<clap::Error> for ParseFailure {
    fn from(error: clap::Error) -> Self {
        Self {
            message: error.to_string(),
            error,
        }
    }
}

pub(crate) fn parse_with(
    export_only: bool,
    args: impl IntoIterator<Item = impl Into<OsString>>,
) -> Result<Cli, ParseFailure> {
    let mut root = parser(export_only);
    root.build();
    let mut scope = Scope {
        root: &root,
        cmd: &root,
        export_only,
    };
    let mut extras = Vec::new();
    let mut argv = vec![OsString::from(root.get_name())];
    let syntax = scope.normalize(args.into_iter().map(Into::into), &mut extras, &mut argv);
    // argparse converts each value before consuming the next option. Even
    // when normalization stopped early, check the completed prefix once.
    // Required options are checked only after all syntax has been consumed.
    let parsed = root.clone().try_get_matches_from(argv);
    if let Err(failure) = syntax {
        if let Err(error) = parsed
            && matches!(
                error.kind(),
                ErrorKind::InvalidValue | ErrorKind::ValueValidation
            )
        {
            return Err(scope.validation(error));
        }
        return Err(failure);
    }
    let matches = parsed.map_err(|error| scope.validation(error))?;
    // argparse checks extras only after help, value parsing and required
    // options, and always reports them against the top-level parser.
    if !extras.is_empty() {
        scope.cmd = &root;
        return Err(scope.syntax(
            ErrorKind::UnknownArgument,
            format!("unrecognized arguments: {}", extras.join(" ")),
        ));
    }
    if export_only {
        Ok(Cli {
            data_dir: None,
            command: matches
                .subcommand()
                .map(|_| Command::from_arg_matches(&matches))
                .transpose()?,
        })
    } else {
        Ok(Cli::from_arg_matches(&matches)?)
    }
}

struct Scope<'a> {
    root: &'a clap::Command,
    cmd: &'a clap::Command,
    export_only: bool,
}

impl<'a> Scope<'a> {
    // Python's help table covers only the root and its direct children.
    // For nested commands, let clap describe the actual command path.
    fn nested(&self) -> bool {
        self.cmd.get_name() != self.root.get_name()
            && self.root.find_subcommand(self.cmd.get_name()).is_none()
    }

    fn diagnostic(&self, reason: &str) -> String {
        if self.nested() {
            let usage = self.cmd.clone().render_usage().to_string();
            let usage = usage.replacen("Usage: ", "usage: ", 1);
            let program = self.cmd.get_bin_name().unwrap_or(self.cmd.get_name());
            return format!("{usage}\n{program}: error: {reason}");
        }
        let text = help::text(self.export_only, self.cmd.get_name());
        let usage = text.split_once("\n\n").unwrap().0;
        let program = usage
            .strip_prefix("usage: ")
            .unwrap()
            .split_once(" [-h]")
            .unwrap()
            .0;
        format!("{usage}\n{program}: error: {reason}")
    }

    fn syntax(&self, kind: ErrorKind, reason: String) -> ParseFailure {
        ParseFailure {
            error: clap::Error::raw(kind, &reason),
            message: self.diagnostic(&reason),
        }
    }

    fn validation(&self, error: clap::Error) -> ParseFailure {
        if self.nested() && error.kind() == ErrorKind::ArgumentConflict {
            let message = error.to_string().replacen("Usage: ", "usage: ", 1);
            return ParseFailure { error, message };
        }
        let reason = match error.get(ContextKind::InvalidArg) {
            Some(ContextValue::Strings(names))
                if error.kind() == ErrorKind::MissingRequiredArgument =>
            {
                let missing = names
                    .iter()
                    .map(|name| self.option_name(name))
                    .collect::<Vec<_>>();
                format!(
                    "the following arguments are required: {}",
                    missing.join(", ")
                )
            }
            Some(ContextValue::String(name))
                if let Some(ContextValue::String(value)) = error.get(ContextKind::InvalidValue) =>
            {
                let name = self.option_name(name);
                let reason = match error.get(ContextKind::ValidValue) {
                    Some(ContextValue::Strings(values)) if !values.is_empty() => {
                        invalid_choice(value, values.iter().map(String::as_str))
                    }
                    _ => format!("invalid int value: {}", quoted(value)),
                };
                format!("argument {name}: {reason}")
            }
            _ => return error.into(),
        };
        ParseFailure {
            error,
            message: self.diagnostic(&reason),
        }
    }

    fn option_name(&self, rendered: &str) -> String {
        self.cmd
            .get_arguments()
            .find(|arg| arg.to_string() == rendered)
            .map(label)
            .unwrap_or_else(|| rendered.to_owned())
    }

    fn matching_option(&self, word: &str) -> Result<Option<&'a clap::Arg>, ParseFailure> {
        let key = word.split_once('=').map_or(word, |(key, _)| key);
        if let Some(long) = key.strip_prefix("--") {
            let mut matches = Vec::new();
            for arg in self.cmd.get_arguments() {
                if let Some(name) = arg.get_long() {
                    if name == long {
                        return Ok(Some(arg));
                    }
                    if name.starts_with(long) {
                        matches.push(arg);
                    }
                }
            }
            if matches.len() > 1 {
                let choices = matches
                    .iter()
                    .map(|arg| format!("--{}", arg.get_long().unwrap()))
                    .collect::<Vec<_>>();
                return Err(self.syntax(
                    ErrorKind::UnknownArgument,
                    format!(
                        "ambiguous option: {word} could match {}",
                        choices.join(", ")
                    ),
                ));
            }
            return Ok(matches.pop());
        }
        Ok(self
            .cmd
            .get_arguments()
            .find(|arg| arg.get_short().is_some_and(|c| key[1..].starts_with(c))))
    }

    /// Walk a short-flag cluster such as `-hoout` the way argparse does.
    /// An unknown letter ends it, and a value option takes the rest of the
    /// token or the next one. True when it holds help and parses cleanly.
    fn cluster_asks_for_help(
        &self,
        first: &clap::Arg,
        mut rest: &str,
        next: Option<&OsString>,
    ) -> Result<bool, ParseFailure> {
        let mut help = first.get_long() == Some("help");
        while let Some(c) = rest.chars().next() {
            let Some(arg) = self
                .cmd
                .get_arguments()
                .find(|arg| arg.get_short() == Some(c))
            else {
                break;
            };
            rest = &rest[c.len_utf8()..];
            if arg.get_action().takes_values() {
                if rest.is_empty()
                    && next.is_none_or(|v| self.looks_like_option(&v.to_string_lossy()))
                {
                    return Err(self.syntax(
                        ErrorKind::InvalidValue,
                        format!("argument {}: expected one argument", label(arg)),
                    ));
                }
                break;
            }
            help |= arg.get_long() == Some("help");
        }
        Ok(help)
    }

    fn looks_like_option(&self, value: &str) -> bool {
        let Some(rest) = value.strip_prefix('-') else {
            return false;
        };
        // argparse treats -[.]digit as positional even with a suffix.
        let numeric = rest
            .strip_prefix('.')
            .unwrap_or(rest)
            .starts_with(|c: char| decimal::ascii(c).is_ascii_digit());
        let key = value.split_once('=').map_or(value, |(key, _)| key);
        // argparse recognizes an attached short value before checking for
        // spaces in an otherwise unknown option (e.g. "-omy file.json").
        !rest.is_empty()
            && !numeric
            && (!key.contains(' ')
                || self.cmd.get_arguments().any(|arg| {
                    arg.get_action().takes_values()
                        && arg.get_short().is_some_and(|c| rest.starts_with(c))
                }))
    }

    // Attach values so clap accepts negative IDs, paths and other values
    // with argparse's token boundaries. Leave type checks to clap.
    fn normalize(
        &mut self,
        args: impl Iterator<Item = OsString>,
        extras: &mut Vec<String>,
        result: &mut Vec<OsString>,
    ) -> Result<(), ParseFailure> {
        let mut invalid_paths = Vec::<(&str, usize, OsString)>::new();
        let mut tokens = args.peekable();
        while let Some(mut token) = tokens.next() {
            let root = self.cmd.get_name() == self.root.get_name();
            let after_separator = token == "--";
            if after_separator {
                if !root || tokens.peek().is_none() {
                    extras.push("--".into());
                    extras.extend(tokens.map(|v| v.to_string_lossy().into_owned()));
                    break;
                }
                token = tokens.next().unwrap();
            }
            let word = token.to_string_lossy();
            if !after_separator && self.looks_like_option(&word) {
                let Some(arg) = self.matching_option(&word)? else {
                    extras.push(word.into_owned());
                    continue;
                };
                let separate = !word.contains('=') && (word.starts_with("--") || word.len() == 2);
                if arg.get_action().takes_values() {
                    if separate {
                        if tokens
                            .peek()
                            .is_none_or(|v| self.looks_like_option(&v.to_string_lossy()))
                        {
                            return Err(self.syntax(
                                ErrorKind::InvalidValue,
                                format!("argument {}: expected one argument", label(arg)),
                            ));
                        }
                        token.push("=");
                        token.push(tokens.next().unwrap());
                    }
                    // An unused path need not fit the public String fields.
                    // Keep the original bytes for clap to reject if the path
                    // survives. Never substitute a lossy filesystem target.
                    if let Some(
                        name @ ("data-dir" | "output" | "path" | "source" | "source-media"),
                    ) = arg.get_long()
                    {
                        invalid_paths.retain(|(key, ..)| *key != name);
                        if token.to_str().is_none() {
                            invalid_paths.push((name, result.len(), token));
                            continue;
                        }
                    }
                } else if !word.starts_with("--")
                    && word.len() > 2
                    && !word[2..].starts_with('=')
                    && self.cluster_asks_for_help(arg, &word[2..], tokens.peek())?
                {
                    // argparse reads the rest of a short flag's token as more
                    // short options: -hoout=path is -h -o out=path.
                    result.push("--help".into());
                    return Ok(());
                } else if let Some((_, value)) = word.split_once('=') {
                    return Err(self.syntax(
                        ErrorKind::TooManyValues,
                        format!(
                            "argument {}: ignored explicit argument {}",
                            label(arg),
                            quoted(value)
                        ),
                    ));
                } else if arg.get_long() == Some("help") {
                    result.push("--help".into());
                    return Ok(());
                }
            } else if root {
                self.cmd = self.root.find_subcommand(word.as_ref()).ok_or_else(|| {
                    let name = if self.export_only {
                        "command"
                    } else {
                        "<command>"
                    };
                    let choice = invalid_choice(
                        &word,
                        self.root
                            .get_subcommands()
                            .map(clap::Command::get_name)
                            .chain(
                                ["config", "viewer"]
                                    .into_iter()
                                    .filter(|_| !self.export_only),
                            ),
                    );
                    self.syntax(
                        ErrorKind::InvalidSubcommand,
                        format!("argument {name}: {choice}"),
                    )
                })?;
            } else if let Some(child) = self.cmd.find_subcommand(word.as_ref()) {
                self.cmd = child;
            } else {
                extras.push(word.into_owned());
                continue;
            }
            result.push(token);
        }
        // Restore in reverse order so each original insertion index stays valid.
        for (_, index, token) in invalid_paths.into_iter().rev() {
            result.insert(index, token);
        }
        Ok(())
    }
}

fn label(arg: &clap::Arg) -> String {
    let short = arg
        .get_short()
        .map_or_else(String::new, |c| format!("-{c}/"));
    format!("{short}--{}", arg.get_long().unwrap())
}

fn invalid_choice<'a>(value: &str, choices: impl Iterator<Item = &'a str>) -> String {
    let choices = choices.map(quoted).collect::<Vec<_>>().join(", ");
    format!("invalid choice: {} (choose from {choices})", quoted(value))
}

fn quoted(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::from(quote);
    for c in value.chars() {
        match c {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            c if c == quote => {
                result.push('\\');
                result.push(c);
            }
            c if c.is_control() => result.push_str(&format!("\\x{:02x}", c as u32)),
            c => result.push(c),
        }
    }
    result.push(quote);
    result
}
