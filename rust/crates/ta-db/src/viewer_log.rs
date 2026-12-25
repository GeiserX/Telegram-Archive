// SPDX-License-Identifier: GPL-3.0-or-later
//! Log lines shared by viewer crates, under the names 9.x gives them.
//!
//! Uses a `tokio::task_local!` sink (compiled only for tests) so tests can
//! capture log lines for their own async task without process-global state,
//! parallel interference, or leaked sinks after a panic. Every emitted line
//! strips control characters and Unicode line/paragraph separators so
//! untrusted input can never inject a second log line.

use log::{Level, Metadata};
use std::fmt;
#[cfg(any(test, feature = "test-log"))]
use std::{
    future::Future,
    sync::{Arc, Mutex},
};

#[cfg(any(test, feature = "test-log"))]
tokio::task_local! {
    static SINK: Arc<Mutex<Vec<String>>>;
}

fn is_forbidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

fn sanitize(message: &str) -> String {
    if !message.chars().any(is_forbidden) {
        return message.to_owned();
    }
    message
        .chars()
        .map(|c| if is_forbidden(c) { ' ' } else { c })
        .collect()
}

/// Print the log lines of this process in the form of the viewer.
pub fn install() {
    ta_say::log_viewer();
}

/// The name of a line. The functions of this module use [`MAIN`].
#[derive(Clone, Copy)]
pub struct Name(&'static str);

const MAIN: Name = Name("telegram_archive.web.main");
pub const PUSH: Name = Name("telegram_archive.web.push");
pub const REALTIME: Name = Name("telegram_archive.realtime");
pub const ADAPTER: Name = Name("telegram_archive.db.adapter");

impl Name {
    pub fn info(self, message: impl fmt::Display) {
        emit(Level::Info, self, &message.to_string());
    }

    pub fn warn(self, message: impl fmt::Display) {
        emit(Level::Warn, self, &message.to_string());
    }

    pub fn error(self, message: impl fmt::Display) {
        emit(Level::Error, self, &message.to_string());
    }
}

fn emit(level: Level, Name(name): Name, message: &str) {
    let clean = sanitize(message);
    let label = match level {
        Level::Warn => "WARNING",
        level => level.as_str(),
    };
    let line = format!("{label} - {clean}");
    #[cfg(any(test, feature = "test-log"))]
    let _ = SINK.try_with(|sink| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(line.clone());
        }
    });
    let metadata = Metadata::builder().level(level).target(name).build();
    if log::logger().enabled(&metadata) {
        log::log!(target: name, level, "{clean}");
    } else {
        // A program that installs no logger still shows the line.
        ta_say::err!("{line}");
    }
}

pub fn info(message: impl fmt::Display) {
    MAIN.info(message);
}

pub fn warn(message: impl fmt::Display) {
    MAIN.warn(message);
}

pub fn error(message: impl fmt::Display) {
    MAIN.error(message);
}

/// Capture every viewer log line emitted within `f` on the current async task.
/// Teardown is guaranteed on normal return and on panic because the task-local
/// frame drops when the future unwinds. Only compiled for tests.
#[cfg(any(test, feature = "test-log"))]
pub async fn capture<F, Fut>(f: F) -> Vec<String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
{
    let sink = Arc::new(Mutex::new(Vec::new()));
    SINK.scope(Arc::clone(&sink), f()).await;
    sink.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test runs itself again as a child process, because a logger belongs
    /// to one process.
    #[test]
    fn lines_have_the_form_of_9x_and_none_is_lost_without_a_logger() {
        const LOGGER: &str = "TA_TEST_VIEWER_LOGGER";
        if let Ok(logger) = std::env::var(LOGGER) {
            if logger == "viewer" {
                install();
            }
            error("first\nforged");
            PUSH.warn("second");
            REALTIME.info("third");
            return;
        }
        let run = |logger| {
            let mut again = std::process::Command::new(std::env::current_exe().unwrap());
            let name =
                "viewer_log::tests::lines_have_the_form_of_9x_and_none_is_lost_without_a_logger";
            again.args(["--exact", name, "--nocapture"]);
            let output = again.env(LOGGER, logger).output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stderr).unwrap()
        };
        let text = run("viewer");
        let time = "2026-01-01 00:00:00,000".len();
        let lines: Vec<_> = text.lines().map(|line| line.split_at(time)).collect();
        assert!(lines.iter().all(|l| l.0.as_bytes()[19] == b','), "{text}");
        let lines: Vec<_> = lines.iter().map(|l| l.1).collect();
        let expected = [
            " - telegram_archive.web.main - ERROR - first forged",
            " - telegram_archive.web.push - WARNING - second",
            " - telegram_archive.realtime - INFO - third",
        ];
        assert_eq!(lines, expected);
        let expected = ["ERROR - first forged", "WARNING - second", "INFO - third"];
        assert_eq!(run("none").lines().collect::<Vec<_>>(), expected);
    }

    #[tokio::test]
    async fn capture_isolates_parallel_tasks() {
        let a = tokio::spawn(async {
            capture(|| async {
                info("task-a-line-1");
                tokio::task::yield_now().await;
                warn("task-a-line-2");
            })
            .await
        });
        let b = tokio::spawn(async {
            capture(|| async {
                error("task-b-line-1");
            })
            .await
        });
        let lines_a = a.await.unwrap();
        let lines_b = b.await.unwrap();
        assert_eq!(
            lines_a,
            vec!["INFO - task-a-line-1", "WARNING - task-a-line-2"]
        );
        assert_eq!(lines_b, vec!["ERROR - task-b-line-1"]);
    }

    #[tokio::test]
    async fn capture_tears_down_on_panic() {
        let panicking = tokio::spawn(async {
            let _ = capture(|| async {
                warn("before-panic");
                panic!("simulated panic inside capture");
            })
            .await;
        });
        assert!(panicking.await.unwrap_err().is_panic());

        let after = capture(|| async {
            info("clean-after-panic");
        })
        .await;
        assert_eq!(after, vec!["INFO - clean-after-panic"]);
    }

    #[tokio::test]
    async fn emit_strips_control_characters_preventing_log_injection() {
        let lines = capture(|| async {
            warn("first line\nINFO - forged second line\r\t\0tail");
        })
        .await;
        assert_eq!(lines.len(), 1, "got: {lines:?}");
        assert!(!lines[0].contains('\n') && !lines[0].contains('\r') && !lines[0].contains('\0'));
        assert!(lines[0].starts_with("WARNING - first line INFO - forged second line"));
    }

    #[tokio::test]
    async fn emit_replaces_unicode_line_and_paragraph_separators() {
        let lines = capture(|| async {
            warn("first\u{2028}second\u{2029}third");
        })
        .await;
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].contains('\u{2028}') && !lines[0].contains('\u{2029}'),
            "U+2028/U+2029 must be replaced, got: {:?}",
            lines[0]
        );
        assert_eq!(lines[0], "WARNING - first second third");
    }
}
