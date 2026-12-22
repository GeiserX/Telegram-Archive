// SPDX-License-Identifier: GPL-3.0-or-later
//! Catch the log lines of one test: `WARN telegram_backup: text`.
//!
//! Included by path where a crate tests its lines. A thread that does not
//! catch has no logger, so its lines go to stderr as in any program without
//! one. A runtime with worker threads would lose lines: use the one-thread
//! runtime.
use std::{cell::RefCell, sync::Once};

thread_local! {
    static CAUGHT: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

struct Catch;

impl log::Log for Catch {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target().starts_with("telegram_archive.") && CAUGHT.with_borrow(Option::is_some)
    }

    fn log(&self, record: &log::Record<'_>) {
        CAUGHT.with_borrow_mut(|caught| {
            if let Some(lines) = caught
                && let Some(name) = record.target().strip_prefix("telegram_archive.")
            {
                lines.push(format!("{} {name}: {}", record.level(), record.args()));
            }
        });
    }

    fn flush(&self) {}
}

/// Catch this thread's lines from now on.
pub fn start() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        log::set_logger(&Catch).unwrap();
        log::set_max_level(log::LevelFilter::Debug);
    });
    CAUGHT.set(Some(Vec::new()));
}

/// The lines since [`start`], or since the last call.
pub fn take() -> Vec<String> {
    CAUGHT.with_borrow_mut(|caught| caught.as_mut().map(std::mem::take).unwrap_or_default())
}
