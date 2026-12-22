// SPDX-License-Identifier: GPL-3.0-or-later
//! The log lines of one test. A logger belongs to a process, and the tests of
//! a crate share theirs.
use log::Level;
use std::{cell::RefCell, fmt, marker::PhantomData};

thread_local! {
    static LINES: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Holds the lines that this thread logs, until it is dropped.
pub struct Captured(PhantomData<*const ()>);

/// Hold the lines of this thread as `WARNING - telegram_archive.name - text`.
/// A test on a runtime with one thread sees the lines of all its tasks.
pub fn capture() -> Captured {
    LINES.with_borrow_mut(|lines| *lines = Some(Vec::new()));
    Captured(PhantomData)
}

impl Captured {
    /// The lines since the last call.
    pub fn take(&self) -> Vec<String> {
        LINES.with_borrow_mut(|lines| lines.as_mut().map(std::mem::take).unwrap_or_default())
    }
}

impl Drop for Captured {
    fn drop(&mut self) {
        LINES.with_borrow_mut(|lines| *lines = None);
    }
}

/// Whether a test holds the lines of this thread, and so took this one.
pub(crate) fn took(level: Level, target: &str, text: fmt::Arguments<'_>) -> bool {
    LINES.with_borrow_mut(|lines| {
        let Some(lines) = lines else { return false };
        let level = match level {
            Level::Warn => "WARNING",
            level => level.as_str(),
        };
        lines.push(format!("{level} - {target} - {text}"));
        true
    })
}

#[test]
fn a_test_reads_its_own_lines_until_it_ends() {
    let log = capture();
    crate::say!(Warn, "one", "first {}", 1);
    crate::say_to!(&mut Vec::new(), Info, "two", "second").unwrap();
    let expected = [
        "WARNING - telegram_archive.one - first 1",
        "INFO - telegram_archive.two - second",
    ];
    assert_eq!(log.take(), expected);
    assert!(log.take().is_empty());
    drop(log);
    let mut out = Vec::new();
    crate::say_to!(&mut out, Info, "two", "third").unwrap();
    assert_eq!(out, b"third\n");
}
