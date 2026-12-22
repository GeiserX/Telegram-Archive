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

#[cfg(test)]
pub(crate) async fn capture<F, Fut>(f: F) -> Vec<String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    ta_db::viewer_log::capture(f).await
}
