// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnostics and command output that never panic.
//!
//! `eprintln!` and `println!` panic when their pipe is closed, and the panic
//! skips whatever cleanup comes after them: a client shutdown, a teardown, a
//! lock release. Code outside tests reports through this crate instead.
#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stdout, clippy::print_stderr))]

use std::{
    fmt,
    io::{self, Write},
};

/// Write one diagnostic line to stderr. A failed write loses the line and
/// nothing else, so a report can never decide whether cleanup runs.
pub fn err_line(args: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{args}");
}

/// A diagnostic stream whose failed writes lose their text and nothing else.
/// Wrap stderr in it where a program receives the stream, so that no later
/// `?` on a diagnostic can end a command.
pub struct BestEffort<'a>(pub &'a mut dyn Write);

impl Write for BestEffort<'_> {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        let _ = self.0.write_all(text);
        Ok(text.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        let _ = self.0.flush();
        Ok(())
    }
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

/// `err!("...", args)`: one best-effort line to stderr. See [`err_line`].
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
