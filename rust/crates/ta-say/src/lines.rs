// SPDX-License-Identifier: GPL-3.0-or-later
//! The `log` lines of our own crates, in the form 9.x gives its log.
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::{
    fmt,
    io::{self, Write},
};

/// The parts of the program whose lines are printed. No library is one.
/// `telegram_archive.*` is a target that already has its name of 9.x.
const PRINTED: [&str; 4] = ["ta_db", "ta_notify", "ta_thumbnails", "telegram_archive"];

/// The statements that DB_ECHO asks for. Their text holds no bound value.
const ECHO: &str = "sqlx::query";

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

/// Log one line under a name of 9.x. A program without a logger still shows
/// the text on stderr.
pub fn log_line(level: Level, target: &'static str, text: fmt::Arguments<'_>) {
    if !logged(level, target, text) {
        crate::err_line(text);
    }
}

/// As [`log_line`], but a program without a logger writes the text to `out`.
pub fn log_line_to(
    out: &mut dyn Write,
    level: Level,
    target: &'static str,
    text: fmt::Arguments<'_>,
) -> io::Result<()> {
    if logged(level, target, text) {
        return Ok(());
    }
    writeln!(out, "{text}")
}

/// Whether a logger took the line. It took a line that its level hides too.
fn logged(level: Level, target: &'static str, text: fmt::Arguments<'_>) -> bool {
    let metadata = Metadata::builder().level(level).target(target).build();
    let logger = log::logger().enabled(&metadata);
    if logger {
        log::log!(target: target, level, "{text}");
    }
    logger
}

impl Log for Lines {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        let part = target.split([':', '.']).next();
        target == ECHO || part.is_some_and(|part| PRINTED.contains(&part))
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let time = chrono::Local::now().format(self.time);
            let echo = record.target() == ECHO;
            let name = if echo { "db.base" } else { record.target() };
            let name = name.replace("::", ".");
            let name = ["telegram_archive.", "ta_", "notify."]
                .iter()
                .fold(&*name, |name, part| name.trim_start_matches(part));
            let level = match record.level() {
                // They come as errors, so that no LOG_LEVEL but CRITICAL hides them.
                Level::Error if echo => "INFO",
                Level::Warn => "WARNING",
                level => level.as_str(),
            };
            let text = record.args();
            crate::err!("{time} - telegram_archive.{name} - {level} - {text}");
        }
    }

    fn flush(&self) {}
}
