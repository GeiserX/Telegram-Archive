// SPDX-License-Identifier: GPL-3.0-or-later
//! The `log` lines of our own crates, in the form 9.x gives its log.
use crate::replay;
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::{
    fmt,
    io::{self, Write},
};

/// The parts of the program whose lines are printed. No library is one. Two
/// records of one library become a line of ours, see [`replay`].
/// `telegram_archive.*` is a target that already has its name of 9.x.
const PRINTED: [&str; 4] = ["ta_db", "ta_notify", "ta_thumbnails", "telegram_archive"];

struct Lines {
    /// The viewer's times carry milliseconds, as in 9.x.
    time: &'static str,
    level: LevelFilter,
    /// Whether to look for dropped replays in the records of the library.
    replays: bool,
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
    install(Lines {
        time: "%F %T",
        level,
        replays: level >= LevelFilter::Warn,
    });
}

/// The viewer always logs from INFO up.
pub fn log_viewer() {
    install(Lines {
        time: "%F %T,%3f",
        level: LevelFilter::Info,
        replays: false,
    });
}

fn install(lines: Lines) {
    // The library reports a dropped channel replay at its lowest level.
    let level = if lines.replays {
        LevelFilter::Trace
    } else {
        lines.level
    };
    // One logger, for the life of the process.
    if log::set_logger(Box::leak(Box::new(lines))).is_ok() {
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
    #[cfg(any(test, feature = "test-log"))]
    if crate::captured::took(level, target, text) {
        return true;
    }
    let metadata = Metadata::builder().level(level).target(target).build();
    let logger = log::logger().enabled(&metadata);
    if logger {
        log::log!(target: target, level, "{text}");
    }
    logger
}

impl Lines {
    fn print(&self, level: Level, name: &str, text: fmt::Arguments<'_>) {
        if level > self.level {
            return;
        }
        let time = chrono::Local::now().format(self.time);
        let level = match level {
            Level::Warn => "WARNING",
            level => level.as_str(),
        };
        crate::err!("{time} - {name} - {level} - {text}");
    }
}

/// Whether a line of this target is one of ours.
fn ours(target: &str) -> bool {
    let part = target.split([':', '.']).next();
    part.is_some_and(|part| PRINTED.contains(&part))
}

impl Log for Lines {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        ours(metadata.target())
            || self.replays
                && metadata.level() >= Level::Debug
                && metadata.target() == replay::LIBRARY
    }

    fn log(&self, record: &Record<'_>) {
        if ours(record.target()) {
            let name = record.target().replace("::", ".");
            let name = ["telegram_archive.", "ta_", "notify."]
                .iter()
                .fold(&*name, |name, part| name.trim_start_matches(part));
            let name = format!("telegram_archive.{name}");
            self.print(record.level(), &name, *record.args());
        } else if self.enabled(record.metadata())
            && let Some(text) = replay::dropped(record)
        {
            self.print(Level::Warn, replay::NAME, format_args!("{text}"));
        }
    }

    fn flush(&self) {}
}

#[test]
fn no_other_library_record_is_enabled() {
    let logger = |level, replays| Lines {
        time: "%F",
        level,
        replays,
    };
    let enabled = |lines: Lines, level, target| {
        lines.enabled(&Metadata::builder().level(level).target(target).build())
    };
    let archive = || logger(LevelFilter::Info, true);
    for level in Level::iter() {
        for target in [
            "sqlx::query",
            "ta_db",
            "ta_db::connect",
            "grammers_mtsender::sender",
            "grammers_session",
            "grammers_session::message_box::adaptor",
        ] {
            assert!(!enabled(archive(), level, target), "{target}");
        }
        let used = level >= Level::Debug;
        assert_eq!(enabled(archive(), level, replay::LIBRARY), used);
        let viewer = logger(LevelFilter::Info, false);
        assert!(!enabled(viewer, level, replay::LIBRARY));
    }
}
