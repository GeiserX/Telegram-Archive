// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured stderr logging for viewer push and internal bridge events.

#[allow(dead_code)]
pub(crate) fn info(message: impl std::fmt::Display) {
    ta_db::viewer_log::info(message);
}

#[allow(dead_code)]
pub(crate) fn warn(message: impl std::fmt::Display) {
    ta_db::viewer_log::warn(message);
}

#[allow(dead_code)]
pub(crate) fn error(message: impl std::fmt::Display) {
    ta_db::viewer_log::error(message);
}

/// Lets one line through in ten seconds: the time 9.x waits before it checks
/// a session again after a database error.
#[derive(Default)]
pub(crate) struct Seldom(std::sync::Mutex<Option<tokio::time::Instant>>);

impl Seldom {
    pub(crate) fn due(&self) -> bool {
        let now = tokio::time::Instant::now();
        let mut last = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let due = last.is_none_or(|last| now - last >= std::time::Duration::from_secs(10));
        if due {
            *last = Some(now);
        }
        due
    }
}

#[cfg(test)]
pub(crate) async fn capture<F, Fut>(f: F) -> Vec<String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    ta_db::viewer_log::capture(f).await
}
