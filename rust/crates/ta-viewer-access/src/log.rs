// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured stderr logging for viewer access events.
#[cfg(test)]
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
static CAPTURE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
#[cfg(test)]
static CAPTURED: OnceLock<Mutex<Option<Vec<String>>>> = OnceLock::new();

#[allow(dead_code)]
fn emit(level: &str, message: &str) {
    let line = format!("{level} - {message}");
    #[cfg(test)]
    if let Some(slot) = CAPTURED.get()
        && let Ok(mut guard) = slot.lock()
        && let Some(lines) = guard.as_mut()
    {
        lines.push(line.clone());
    }
    eprintln!("{line}");
}

#[allow(dead_code)]
pub(crate) fn info(message: impl std::fmt::Display) {
    emit("INFO", &message.to_string());
}

#[allow(dead_code)]
pub(crate) fn warn(message: impl std::fmt::Display) {
    emit("WARNING", &message.to_string());
}

#[allow(dead_code)]
pub(crate) fn error(message: impl std::fmt::Display) {
    emit("ERROR", &message.to_string());
}

#[cfg(test)]
pub(crate) async fn capture<F, Fut>(f: F) -> Vec<String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let _serial = CAPTURE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let slot = CAPTURED.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    f().await;
    slot.lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default()
}
