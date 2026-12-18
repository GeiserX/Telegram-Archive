// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stdout, clippy::print_stderr))]
use std::{ffi::OsString, io, path::PathBuf, process::ExitCode};
use ta_config::v10::{Loaded, Role, commands};

fn main() -> ExitCode {
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    if args == ["--version"] {
        return ExitCode::from(ta_say::status(ta_say::out!(
            "telegram-archive {}",
            ta_export::APP_VERSION
        )));
    }
    let mut file = None;
    let mut role = Role::Backup;
    while let Some(first) = args.first().and_then(|s| s.to_str()) {
        if first == "viewer" && role == Role::Backup {
            role = Role::Viewer;
            args.remove(0);
        } else if first == "--env-file" || first.starts_with("--env-file=") {
            let option = args.remove(0);
            let path = if option == "--env-file" {
                (!args.is_empty()).then(|| args.remove(0))
            } else {
                option
                    .to_str()
                    .and_then(|s| s.strip_prefix("--env-file="))
                    .map(OsString::from)
            };
            let Some(path) = path.filter(|p| !p.is_empty() && file.is_none()) else {
                ta_say::err!("Use --env-file PATH once before the command.");
                return ExitCode::from(2);
            };
            file = Some(PathBuf::from(path));
        } else {
            break;
        }
    }
    if args.first().is_some_and(|v| v == "config") && args.len() > 1 {
        let Ok(options) = args[1..]
            .iter()
            .cloned()
            .map(OsString::into_string)
            .collect::<Result<Vec<_>, _>>()
        else {
            ta_say::err!("Invalid config option.");
            return ExitCode::from(2);
        };
        let mut loaded = if options.first().is_some_and(|v| v == "docs") {
            Loaded::read(role, Default::default(), None, true)
        } else {
            Loaded::from_process(role, file.as_deref())
        };
        if role == Role::Backup
            && options.first().is_some_and(|v| v == "check")
            && let Some(error) = loaded.schedule_error()
        {
            loaded.report.errors.push(error);
        }
        if options.first().is_some_and(|v| v == "check")
            && let Some(config) = loaded.config()
            && let Err(error) = ta_db::Database::check_config(config)
        {
            loaded.report.errors.push(format!("DATABASE_URL: {error}"));
        }
        if role == Role::Viewer
            && options.first().is_some_and(|v| v == "check")
            && let Some(config) = loaded.config()
        {
            let warning = match ta_db::Database::configured_backup_matches(config) {
                Ok(Some(true)) => None,
                Ok(Some(false)) => Some(
                    "Viewer and backup database locations or revisions differ. Check DATABASE_URL, DB_TYPE and the archive mount.",
                ),
                _ => Some(
                    "The backup database location could not be verified. Check the archive mount and start the backup first.",
                ),
            };
            if let Some(warning) = warning {
                loaded.report.warnings.push(warning.into());
            }
        }
        if role == Role::Backup
            && options.first().is_some_and(|v| v == "check")
            && let Some(config) = loaded.config()
            && let Err(error) = config.validate_credentials()
        {
            loaded.report.errors.push(error.to_string());
        }
        let report = if options.first().is_some_and(|v| v == "migrate") {
            loaded.migration_report()
        } else {
            loaded.report
        };
        let code = commands::run(
            &options,
            &report,
            &mut io::stdout().lock(),
            &mut io::stderr().lock(),
        );
        return ExitCode::from(code as u8);
    }
    if role == Role::Viewer && !args.is_empty() {
        if args == ["--help"] || args == ["-h"] {
            return ExitCode::from(ta_say::status(ta_say::out!(
                "Usage: telegram-archive viewer [config <check|show|migrate|docs>]"
            )));
        }
        ta_say::err!("Unexpected viewer arguments. Use telegram-archive viewer --help.");
        return ExitCode::from(2);
    }
    // Keep help and liveness probes independent of archive and credential settings.
    // A 9.x entry point such as `telegram_archive.listener` runs its command
    // with no arguments, so it loads the settings like any other command.
    // The other 9.x modules ignore argv, so `--help` there runs the command.
    let reads_argv = ta_cli::entry_point().is_none_or(|e| {
        matches!(
            e.split_once('.'),
            Some((_, "" | "__main__" | "export_backup"))
        )
    });
    let check_health = args
        .iter()
        .enumerate()
        .any(|(i, arg)| arg == "check-health" && ta_cli::is_command_prefix(&args[..i]));
    let early = role == Role::Backup
        && ((args.is_empty() && ta_cli::entry_point().is_none())
            || (reads_argv && ta_command::parse(&args).is_err_and(|error| error.exit_code() == 0))
            || check_health);
    let env = if early {
        let settings = if check_health {
            match Loaded::heartbeat(file.as_deref()) {
                Ok(values) => values,
                Err(error) => {
                    ta_say::err!("error: {error}");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            Default::default()
        };
        ta_command::Environment::from_map(&settings)
    } else {
        let loaded = if role == Role::Backup
            && ta_command::parse(&args).is_ok_and(|parsed| {
                matches!(parsed.command, Some(ta_command::Command::Migrate { .. }))
            }) {
            Loaded::database_only(file.as_deref())
        } else {
            Loaded::from_process(role, file.as_deref())
        };
        for warning in &loaded.report.warnings {
            ta_say::err!("warning: {warning}");
        }
        for error in &loaded.report.errors {
            ta_say::err!("error: {error}");
        }
        let Ok(loaded) = loaded.install() else {
            return ExitCode::FAILURE;
        };
        if role == Role::Viewer {
            return ta_viewer::serve();
        }
        ta_command::Environment::from_map(loaded.effective())
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        ta_say::err!("Cannot start the backup runtime.");
        return ExitCode::FAILURE;
    };
    runtime.block_on(ta_cli::run(env, args))
}
