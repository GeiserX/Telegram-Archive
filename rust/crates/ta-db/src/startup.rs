// SPDX-License-Identifier: GPL-3.0-or-later
//! Only viewer startup waits for migrations. Keep request and CLI timeouts unchanged.
use crate::Error;
use std::time::Duration;
use tokio::time::{Instant, sleep};

#[derive(Clone, Copy)]
enum Step {
    Required,
    Optional,
}

impl Error {
    fn startup_kind(&self) -> &Self {
        match self {
            Self::OpenAt { kind, .. } => kind,
            error => error,
        }
    }

    fn contention(&self, step: Step) -> bool {
        match self.startup_kind() {
            Self::Busy | Self::Locked | Self::PoolTimedOut => true,
            // A large statistics query can exceed statement_timeout on every
            // attempt even when no other process holds a database lock.
            Self::Postgres(code) if code == "57014" => matches!(step, Step::Required),
            Self::Postgres(code) => matches!(code.as_str(), "55P03" | "40P01"),
            _ => false,
        }
    }

    fn permissions(&self) -> bool {
        match self.startup_kind() {
            Self::PermissionDenied | Self::ReadOnly | Self::SqliteAccess(_) => true,
            Self::Postgres(code) => matches!(code.as_str(), "42501" | "25006"),
            _ => false,
        }
    }

    fn failure(&self, step: &str) -> String {
        let message = match self {
            Self::UnknownRevision(_) => self.to_string(),
            // OpenAt's Display keeps the sanitized target and driver cause.
            Self::OpenAt { .. } => format!("{step} ({}): {self}", self.diagnostic()),
            _ => format!("{step} ({}).", self.diagnostic()),
        };
        if self.permissions() {
            format!("{message} Check database write permissions.")
        } else {
            message
        }
    }

    // Progress reports need only the type, never the target or driver text.
    fn diagnostic(&self) -> String {
        match self.startup_kind() {
            Self::Busy => "SQLITE_BUSY (5)".into(),
            Self::Locked => "SQLITE_LOCKED (6)".into(),
            Self::ReadOnly => "SQLITE_READONLY (8)".into(),
            Self::SqliteAccess(code) if code & 0xff == 3 => format!("SQLITE_PERM ({code})"),
            Self::SqliteAccess(code) | Self::SqliteNotFound(code) => {
                format!("SQLITE_CANTOPEN ({code})")
            }
            Self::Postgres(code) => format!("PostgreSQL {code}"),
            Self::OtherSchemas(_) => "OtherSchemas".into(),
            Self::Foreign(_) => "Foreign".into(),
            Self::OpenAt { .. } => "OpenAt".into(),
            error => format!("{error:?}"),
        }
    }
}

/// Run one whole transaction again only after it actually fails. A heartbeat
/// must never cancel a pending write. Shutdown can still cancel startup.
pub async fn viewer_startup<T, E: Into<Error>>(
    step: &str,
    run: impl AsyncFnMut() -> Result<T, E>,
) -> Result<T, String> {
    run_step(Step::Required, run)
        .await
        .map_err(|error| error.failure(step))
}

/// Preserve best-effort startup checks on unrelated failures.
pub async fn optional_viewer_startup<T, E: Into<Error>>(
    step: &str,
    run: impl AsyncFnMut() -> Result<T, E>,
) -> Result<Option<T>, String> {
    match run_step(Step::Optional, run).await {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.permissions() => Err(error.failure(step)),
        Err(error) => {
            crate::viewer_log::warn(error.failure(step));
            Ok(None)
        }
    }
}

async fn run_step<T, E: Into<Error>>(
    policy: Step,
    mut run: impl AsyncFnMut() -> Result<T, E>,
) -> crate::Result<T> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(250);
    let mut pending = None::<String>;
    let report = |kind: &str| {
        crate::viewer_log::info(format_args!(
            "Waiting for the backup to finish the database migration… ({}s elapsed, {kind})",
            start.elapsed().as_secs()
        ));
    };
    loop {
        let result = {
            let attempt = run();
            tokio::pin!(attempt);
            loop {
                match tokio::time::timeout(Duration::from_secs(15), &mut attempt).await {
                    Ok(result) => break result,
                    Err(_) => match &pending {
                        Some(kind) => report(kind),
                        None => crate::viewer_log::info(format_args!(
                            "Viewer startup pending ({}s elapsed, database operation in progress)",
                            start.elapsed().as_secs()
                        )),
                    },
                }
            }
        };
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error.into(),
        };
        if !error.contention(policy) {
            return Err(error);
        }
        let detail = error.diagnostic();
        report(&detail);
        pending = Some(detail);
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_classifies_extended_codes_and_sqlstates() {
        for code in [261, 517, 773, 262, 518] {
            let error = Error::sqlite_failure(code);
            assert!(
                error.contention(Step::Required) && !error.permissions(),
                "{code}"
            );
        }
        for code in [264, 520, 776, 1032, 1544, 3, 14] {
            let error = Error::sqlite_failure(code);
            assert!(
                !error.contention(Step::Required) && error.permissions(),
                "{code}"
            );
        }
        for code in ["55P03", "57014", "40P01"] {
            let error = Error::Postgres(code.into());
            assert!(
                error.contention(Step::Required) && !error.permissions(),
                "{code}"
            );
            assert_eq!(error.contention(Step::Optional), code != "57014", "{code}");
        }
        for code in ["42501", "25006"] {
            let error = Error::Postgres(code.into());
            assert!(
                !error.contention(Step::Required) && error.permissions(),
                "{code}"
            );
        }
    }

    #[tokio::test]
    async fn optional_statement_timeout_is_a_warning_after_one_attempt() {
        let mut calls = 0;
        let value = optional_viewer_startup("Initial statistics unavailable", async || {
            calls += 1;
            assert_eq!(calls, 1, "optional query retried after statement timeout");
            Err::<(), _>(Error::Postgres("57014".into()))
        })
        .await
        .unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    async fn viewer_open_keeps_the_safe_postgres_target_and_cause() {
        let url = format!(
            "postgresql://archive:pw-{}@127.0.0.1:1/telegram",
            std::process::id()
        );
        let error = crate::read_stamp(&url).await.unwrap_err();
        let display = error.to_string();
        let mut error = Some(error);
        let message = viewer_startup("Cannot open archive database", async || {
            Err::<(), _>(error.take().unwrap())
        })
        .await
        .unwrap_err();
        assert!(
            message.contains("archive@127.0.0.1:1/telegram"),
            "{message}"
        );
        assert!(message.contains(&display), "{message}");
        assert!(!message.contains("pw-"), "{message}");
    }

    #[tokio::test]
    async fn cantopen_distinguishes_missing_files_from_existing_paths() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("archive.db");
        for mode in ["ro", "rw"] {
            let url = format!("{}?mode={mode}", crate::sqlite_url(&path).unwrap());
            let missing = viewer_startup("Cannot open archive database", || {
                crate::Database::connect(&url)
            })
            .await
            .unwrap_err();
            assert!(
                missing.contains("file not found") && !missing.contains("permissions"),
                "{missing}"
            );
            assert!(
                missing.contains("SQLITE_CANTOPEN") && missing.contains("archive.db"),
                "{missing}"
            );
            assert!(!path.exists());
        }

        // Opening a directory for writing produces CANTOPEN. A read-only
        // directory open can instead reach the first read and fail with IOERR.
        std::fs::create_dir(&path).unwrap();
        let url = format!("{}?mode=rw", crate::sqlite_url(&path).unwrap());
        let existing = viewer_startup("Cannot open archive database", || {
            crate::Database::connect(&url)
        })
        .await
        .unwrap_err();
        assert!(
            existing.contains("permissions") && existing.contains("SQLITE_CANTOPEN"),
            "{existing}"
        );
    }
}
