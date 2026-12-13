use std::{env, path::PathBuf, process::ExitCode};

use clap::Parser;
use ta_merge::{MergeError, MergeOptions, format_report, merge_archives};
use url::Url;

/// Merge another archive into the configured target. Stop both installs first.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// SQLite file path or database URL of the read-only source
    #[arg(long)]
    source: String,
    /// Source media folder (default: media beside a SQLite source)
    #[arg(long, value_name = "DIR")]
    source_media: Option<PathBuf>,
    /// Only merge one source account, selected by label or account ID
    #[arg(long, value_name = "LABEL_OR_ID")]
    account: Option<String>,
    /// Insert empty placeholder parents for orphan rows
    #[arg(long)]
    add_missing_parents: bool,
    /// Print the row counts and media size without writing
    #[arg(long)]
    dry_run: bool,
    /// Use PATH/backups as the backup directory
    #[arg(long, value_name = "PATH")]
    data_dir: Option<PathBuf>,
}

// Exported variables win over the install's .env, as in python-dotenv.
fn setting(name: &str) -> Option<String> {
    ta_config::environment::var(name)
        .ok()
        .filter(|s| !s.is_empty())
}

fn target_url(backup: &std::path::Path) -> ta_merge::Result<String> {
    if let Some(url) = setting("DATABASE_URL") {
        return Ok(url);
    }
    if matches!(
        setting("DB_TYPE")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("postgres" | "postgresql")
    ) {
        let mut url = Url::parse("postgresql://localhost").map_err(|_| MergeError::Database)?;
        if let Some(host) = setting("POSTGRES_HOST") {
            url.set_host(Some(&host))
                .map_err(|_| MergeError::Database)?;
        }
        let port = setting("POSTGRES_PORT")
            .unwrap_or_else(|| "5432".into())
            .parse()
            .map_err(|_| MergeError::Database)?;
        url.set_port(Some(port)).map_err(|_| MergeError::Database)?;
        url.set_username(&setting("POSTGRES_USER").unwrap_or_else(|| "telegram".into()))
            .map_err(|_| MergeError::Database)?;
        url.set_password(setting("POSTGRES_PASSWORD").as_deref())
            .map_err(|_| MergeError::Database)?;
        url.set_path(&setting("POSTGRES_DB").unwrap_or_else(|| "telegram_backup".into()));
        return Ok(url.into());
    }
    let file = "telegram_backup.db";
    let path = setting("DATABASE_PATH")
        .map(PathBuf::from)
        .or_else(|| setting("DATABASE_DIR").map(|d| PathBuf::from(d).join(file)))
        .or_else(|| setting("DB_PATH").map(PathBuf::from))
        .unwrap_or_else(|| backup.join(file));
    path.into_os_string()
        .into_string()
        .map_err(|_| MergeError::File)
}

async fn run(args: Args) -> ta_merge::Result<()> {
    ta_config::environment::load().map_err(|_| MergeError::File)?;
    let backup = args
        .data_dir
        .map(|d| d.join("backups"))
        .or_else(|| setting("BACKUP_PATH").map(PathBuf::from))
        .unwrap_or_else(|| "/data/backups".into());
    let report = merge_archives(&MergeOptions {
        source: args.source,
        source_media: args.source_media,
        account: args.account,
        add_missing_parents: args.add_missing_parents,
        dry_run: args.dry_run,
        target_url: target_url(&backup)?,
        target_media: backup.join("media"),
    })
    .await?;
    for line in format_report(&report) {
        println!("{line}");
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut argv: Vec<_> = env::args_os().collect();
    // Also accept the parent CLI's optional global --data-dir before merge.
    let command = match argv.get(1).and_then(|a| a.to_str()) {
        Some("--data-dir") => 3,
        Some(a) if a.starts_with("--data-dir=") => 2,
        _ => 1,
    };
    if argv.get(command).is_some_and(|a| a == "merge") {
        argv.remove(command);
    }
    let args = match Args::try_parse_from(argv) {
        Ok(args) => args,
        Err(e) if !e.use_stderr() => e.exit(),
        Err(_) => {
            eprintln!("Invalid merge arguments. Run ta-merge --help for usage.");
            return ExitCode::from(2);
        }
    };
    match run(args).await {
        Ok(()) => return ExitCode::SUCCESS,
        Err(MergeError::Refused(reason)) => eprintln!("Merge refused: {reason}"),
        Err(err @ MergeError::CommitUnconfirmed) => eprintln!("Merge failed: {err}."),
        Err(err) => eprintln!("Merge failed: {err}. Nothing was committed to the target database."),
    }
    ExitCode::FAILURE
}
