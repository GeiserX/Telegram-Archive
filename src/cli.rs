//! Command-line surface and dispatch. The parser matches the Python CLI so
//! existing Docker/compose commands keep working unchanged.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use crate::VERSION;
use crate::config::Config;
use crate::error::Result;

/// The Python CLI's top-level help, recorded byte-for-byte from the original.
pub const HELP_TEXT: &str = include_str!("help.txt");

/// `--help` and no arguments print the original CLI's help, so app replay
/// compares the same bytes.
pub fn wants_static_help(args: &[String]) -> bool {
    args.len() <= 1 || (args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help"))
}

#[derive(Parser, Debug)]
#[command(
    name = "telegram-archive",
    version = VERSION,
    about = "Telegram Archive - Automated Telegram Backup",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Base data directory (default: /data). Sets BACKUP_PATH to PATH/backups
    #[arg(long, global = true, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Authenticate with Telegram (interactive)
    Auth {
        /// Log in by scanning a QR code instead of typing a code
        #[arg(long)]
        qr: bool,
    },
    /// Run backup once
    Backup,
    /// Run scheduled backups (default for Docker)
    Schedule,
    /// Export messages to JSON
    Export {
        #[arg(short = 'o', long)]
        output: PathBuf,
        #[arg(short = 'c', long)]
        chat_id: Option<i64>,
        #[arg(short = 's', long)]
        start_date: Option<String>,
        #[arg(short = 'e', long)]
        end_date: Option<String>,
        #[arg(long)]
        changed_since: Option<String>,
    },
    /// Export one chat as JSON or as HTML pages in a ZIP
    ExportChat {
        #[arg(long)]
        chat: String,
        #[arg(long)]
        account: Option<i64>,
        #[arg(long, default_value = "json")]
        format: String,
        #[arg(long)]
        media: Option<String>,
        #[arg(long)]
        max_file_mb: Option<u64>,
        #[arg(long = "no-players", default_value_t = false)]
        no_players: bool,
        #[arg(long = "from", value_name = "DATE")]
        from_date: Option<String>,
        #[arg(long = "to", value_name = "DATE")]
        to_date: Option<String>,
        #[arg(long)]
        changed_since: Option<String>,
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Show backup statistics
    Stats,
    /// Show whether the archive is healthy (exit code 1 if not)
    Status {
        /// Print the status as JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Find media files that are missing or behind a broken link
    CheckMedia {
        #[arg(long, default_value_t = false)]
        repair: bool,
        #[arg(short = 'c', long)]
        chat_id: Option<i64>,
    },
    /// List all backed up chats
    ListChats {
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Import a Telegram Desktop export
    Import {
        #[arg(short = 'p', long)]
        path: PathBuf,
        #[arg(short = 'c', long)]
        chat_id: Option<i64>,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        #[arg(long, default_value_t = false)]
        skip_media: bool,
        #[arg(long, default_value_t = false)]
        merge: bool,
    },
    /// Detect and fill message gaps from failed backups
    FillGaps {
        #[arg(short = 'c', long)]
        chat_id: Option<i64>,
        #[arg(short = 't', long)]
        threshold: Option<i64>,
    },
    /// Create or upgrade the database schema
    Migrate,
    /// Merge another archive's accounts into this archive
    Merge {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        source_media: Option<PathBuf>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long, default_value_t = false)]
        add_missing_parents: bool,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Re-type archived round videos captured before 8.5.0
    ReclassifyRoundVideos {
        #[arg(short = 'c', long)]
        chat_id: Option<i64>,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Fill from Telegram what older releases did not keep
    BackfillDetails {
        #[arg(short = 'c', long)]
        chat_id: Option<i64>,
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Re-sweep one chat so imported forum messages regain their topic
    BackfillTopics {
        #[arg(short = 'c', long)]
        chat_id: i64,
    },
    /// Run the web viewer
    Viewer {
        #[arg(long, default_value_t = 8000)]
        port: u16,
        #[arg(long, default_value = "0.0.0.0")]
        host: String,
    },
}

pub async fn run(mut cli: Cli) -> Result<()> {
    if let Some(dir) = cli.data_dir.take() {
        let data = std::path::absolute(&dir)?;
        unsafe {
            std::env::set_var("BACKUP_PATH", data.join("backups"));
            std::env::set_var("SESSION_DIR", data.join("session"));
        }
        std::fs::create_dir_all(data.join("backups"))?;
        std::fs::create_dir_all(data.join("session"))?;
    }

    let Some(command) = cli.command else {
        use clap::CommandFactory;
        Cli::command().print_help()?;
        return Ok(());
    };

    let cfg = Config::from_env()?;

    match command {
        Command::Auth { qr } => crate::telegram::auth::run(cfg, qr).await,
        Command::Backup => {
            cfg.log_summary();
            crate::telegram::backup::run(cfg).await
        }
        Command::Schedule => {
            cfg.log_summary();
            cfg.log_listener_summary();
            // The scheduler logs and retries failures instead of exiting, so
            // open the archive here: an outdated schema refuses before any
            // loop starts. A fresh database still passes and is created by the
            // scheduler's own first backup.
            drop(crate::db::Database::connect().await?);
            crate::scheduler::run(cfg).await
        }
        Command::Export {
            output,
            chat_id,
            start_date,
            end_date,
            changed_since,
        } => {
            cfg.log_summary();
            crate::export::run_export(cfg, output, chat_id, start_date, end_date, changed_since)
                .await
        }
        Command::ExportChat {
            chat,
            account,
            format,
            media,
            max_file_mb,
            no_players,
            from_date,
            to_date,
            changed_since,
            output,
            force,
        } => {
            cfg.log_summary();
            crate::export::run_export_chat(
                cfg,
                chat,
                account,
                output,
                format,
                media,
                max_file_mb,
                !no_players,
                from_date,
                to_date,
                changed_since,
                force,
            )
            .await
        }
        Command::Stats => {
            cfg.log_summary();
            crate::status::run_stats(cfg).await
        }
        Command::Status { json } => {
            cfg.log_summary();
            crate::status::run_status(cfg, json).await
        }
        Command::CheckMedia { repair, chat_id } => {
            cfg.log_summary();
            crate::media::run_check_media(cfg, repair, false, false, chat_id).await
        }
        Command::ListChats { json } => {
            cfg.log_summary();
            crate::status::run_list_chats(cfg, json).await
        }
        Command::Import {
            path,
            chat_id,
            dry_run,
            skip_media,
            merge,
        } => {
            cfg.log_summary();
            crate::import::run_import(cfg, path, chat_id, dry_run, skip_media, merge).await
        }
        Command::FillGaps { chat_id, threshold } => {
            cfg.log_summary();
            match crate::telegram::backup::run_fill_gaps(cfg, chat_id, threshold).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    eprintln!("Gap-fill failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        Command::Migrate => {
            // `connect` already refuses an archive stamped at any revision but
            // head; print that refusal without anyhow's "Error:" prefix so the
            // actionable instruction reads as one line.
            let db = match crate::db::Database::connect().await {
                Ok(db) => db,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            };
            if let Err(error) = db.init_schema().await {
                eprintln!("{error}");
                std::process::exit(1);
            }
            // An unstamped but current archive (`create_all()` + the
            // entrypoint stamping ladder) has no revision to report. Never
            // claim Alembic head for it: the stamp is what would prove that.
            match db.alembic_revision().await {
                Ok(Some(revision)) if revision == crate::db::ALEMBIC_HEAD => println!(
                    "Database schema is at Alembic head {}",
                    crate::db::ALEMBIC_HEAD
                ),
                Ok(Some(revision)) => {
                    println!("Database schema is at Alembic revision {revision}")
                }
                Ok(None) => println!(
                    "Database schema has no Alembic revision; the schema matches this build ({}-era objects present).",
                    crate::db::ALEMBIC_HEAD
                ),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        Command::Merge {
            source,
            source_media,
            account,
            add_missing_parents,
            dry_run,
        } => {
            crate::export::run_merge(
                cfg,
                source,
                source_media,
                account,
                add_missing_parents,
                dry_run,
            )
            .await
        }
        Command::ReclassifyRoundVideos { chat_id, dry_run } => {
            cfg.log_summary();
            match crate::telegram::backup::run_reclassify_round_videos(cfg, chat_id, dry_run).await
            {
                Ok(()) => Ok(()),
                Err(error) => {
                    // Python's `run_reclassify_round_videos` prints this exact
                    // prefix and returns 1.
                    eprintln!("Reclassification failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        Command::BackfillDetails { chat_id, apply } => {
            cfg.log_summary();
            match crate::telegram::backup::run_backfill_details(cfg, apply, chat_id, None).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    // Python prints the exception type only: the text can
                    // carry a peer or a phone.
                    eprintln!("Details backfill failed: {}", error_kind(&error));
                    std::process::exit(1);
                }
            }
        }
        Command::BackfillTopics { chat_id } => {
            match crate::telegram::backup::run_backfill_topics(cfg, chat_id).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    eprintln!("Topic backfill failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        Command::Viewer { port, host } => crate::web::run_server(cfg, &host, port).await,
    }
}

/// The exception type name Python would print for a failure.
fn error_kind(error: &crate::error::Error) -> &'static str {
    use crate::error::Error;
    match error {
        Error::Config(_) => "ValueError",
        Error::Database(_) => "OperationalError",
        Error::Io(_) => "OSError",
        Error::Http(_) => "HTTPError",
        Error::Image(_) => "UnidentifiedImageError",
        Error::Json(_) => "JSONDecodeError",
        Error::Telegram(_) => "RPCError",
        Error::NotFound => "LookupError",
        Error::Unauthorized => "AuthKeyError",
        Error::Forbidden => "ForbiddenError",
        Error::BadRequest(_) => "ValueError",
        // `Config.validate_credentials` is Python's `ValueError`; it arrives
        // wrapped in `anyhow` here.
        Error::Other(error)
            if error
                .to_string()
                .contains("Missing required Telegram credentials") =>
        {
            "ValueError"
        }
        Error::Other(_) => "Exception",
    }
}
