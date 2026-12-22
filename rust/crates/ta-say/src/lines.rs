// SPDX-License-Identifier: GPL-3.0-or-later
//! The `log` lines of our own crates, in the form 9.x gives its log.
use log::{Level, LevelFilter, Log, Metadata, Record};

/// The parts of the program whose lines are printed. No library is one.
/// `telegram_archive.*` is a target that already has its name of 9.x.
const PRINTED: [&str; 4] = ["ta_db", "ta_notify", "ta_thumbnails", "telegram_archive"];

struct Lines {
    /// The viewer's times carry milliseconds, as in 9.x.
    time: &'static str,
}

/// Print log lines from this `LOG_LEVEL` up. Any other value means INFO.
pub fn log_archive(level: &str) {
    let level = match level.to_uppercase().as_str() {
        "NOTSET" | "DEBUG" => LevelFilter::Debug,
        "WARN" | "WARNING" => LevelFilter::Warn,
        "ERROR" => LevelFilter::Error,
        "CRITICAL" | "FATAL" => LevelFilter::Off,
        _ => LevelFilter::Info,
    };
    install(&Lines { time: "%F %T" }, level);
}

/// The viewer always logs from INFO up.
pub fn log_viewer() {
    let lines = &Lines { time: "%F %T,%3f" };
    install(lines, LevelFilter::Info);
}

fn install(lines: &'static Lines, level: LevelFilter) {
    if log::set_logger(lines).is_ok() {
        log::set_max_level(level);
    }
}

impl Log for Lines {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata
            .target()
            .split([':', '.'])
            .next()
            .is_some_and(|part| PRINTED.contains(&part))
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let time = chrono::Local::now().format(self.time);
            let name = record.target().replace("::", ".");
            let name = ["telegram_archive.", "ta_", "notify."]
                .iter()
                .fold(&*name, |name, part| name.trim_start_matches(part));
            let level = match record.level() {
                Level::Warn => "WARNING",
                level => level.as_str(),
            };
            let text = record.args();
            crate::err!("{time} - telegram_archive.{name} - {level} - {text}");
        }
    }

    fn flush(&self) {}
}
