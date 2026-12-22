// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnostics and command output that never panic.
//!
//! `eprintln!` and `println!` panic when their pipe is closed, and the panic
//! skips whatever cleanup comes after them: a client shutdown, a teardown, a
//! lock release. Code outside tests reports through this crate instead.
#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stdout, clippy::print_stderr))]

#[cfg(any(test, feature = "test-log"))]
mod captured;
mod lines;
mod replay;
#[cfg(any(test, feature = "test-log"))]
pub use captured::{Captured, capture};
pub use lines::{log_archive, log_line, log_line_to, log_viewer};
pub use log::Level;
pub use replay::{Dropped, dropped_replay};

use std::{
    fmt,
    io::{self, Write},
};

/// Write one diagnostic line to stderr. A failed write loses the line and
/// nothing else, so a report can never decide whether cleanup runs.
pub fn err_line(args: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{args}");
}

/// Write one line of a command's product to stdout. The caller decides what
/// a failed write means: [`closed`] tells a reader that went away apart from
/// a real error.
pub fn out_line(args: fmt::Arguments<'_>) -> io::Result<()> {
    writeln!(io::stdout().lock(), "{args}")
}

/// Whether a write failed only because its reader went away, as with
/// `command | head`. That ends the command quietly with [`CLOSED`].
pub fn closed(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::BrokenPipe
}

/// The exit status for a command whose output reader went away: 128 plus
/// SIGPIPE, the status a shell reports when that signal ends a process.
pub const CLOSED: u8 = 141;

/// The exit status after a command's product write: 0 on success,
/// [`CLOSED`] when the reader went away, and 1 after reporting any other
/// write error.
pub fn status(written: io::Result<()>) -> u8 {
    match written {
        Ok(()) => 0,
        Err(e) if closed(&e) => CLOSED,
        Err(e) => {
            err_line(format_args!("Could not write the output ({}).", e.kind()));
            1
        }
    }
}

/// `say!(Warn, "telegram_backup", "...", args)`: one log line of the running
/// program, under the name its logger has in 9.x. See [`log_line`].
#[macro_export]
macro_rules! say {
    ($level:ident, $name:literal, $($arg:tt)*) => {
        $crate::log_line(
            $crate::Level::$level,
            ::std::concat!("telegram_archive.", $name),
            ::std::format_args!($($arg)*),
        )
    };
}

/// `say_to!(err, Warn, "telegram_backup", "...", args)`: [`say!`] for code
/// that reports to a given writer. See [`log_line_to`].
#[macro_export]
macro_rules! say_to {
    ($out:expr, $level:ident, $name:literal, $($arg:tt)*) => {
        $crate::log_line_to(
            &mut *$out,
            $crate::Level::$level,
            ::std::concat!("telegram_archive.", $name),
            ::std::format_args!($($arg)*),
        )
    };
}

/// `err!("...", args)`: one best-effort line to stderr, without time, name and
/// level. Only for command output and usage errors. See [`err_line`].
#[macro_export]
macro_rules! err {
    ($($arg:tt)*) => {
        $crate::err_line(::std::format_args!($($arg)*))
    };
}

/// `out!("...", args)`: one line of product to stdout, as `io::Result<()>`.
/// See [`out_line`].
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::out_line(::std::format_args!($($arg)*))
    };
}
