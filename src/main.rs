//! CLI entry point. Every command mirrors `python -m telegram_archive`.

use clap::Parser;

fn main() -> anyhow::Result<()> {
    telegram_archive::util::init_tracing();
    let args: Vec<String> = std::env::args().collect();
    if telegram_archive::cli::wants_static_help(&args) {
        print!("{}", telegram_archive::cli::HELP_TEXT);
        return Ok(());
    }
    let cli = telegram_archive::cli::Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(telegram_archive::cli::run(cli))?;
    Ok(())
}
