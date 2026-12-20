// SPDX-License-Identifier: GPL-3.0-or-later
//! Only viewer startup waits for migrations. Keep request and CLI timeouts unchanged.
use crate::Error;
use std::time::Duration;
use tokio::time::{Instant, sleep};

impl Error {
    fn startup_kind(self) -> Self {
        match self {
            Self::OpenAt { kind, .. } => *kind,
            error => error,
        }
    }

    fn contention(&self) -> bool {
        match self {
            Self::Busy | Self::Locked | Self::PoolTimedOut => true,
            Self::Postgres(code) => matches!(code.as_str(), "55P03" | "57014" | "40P01"),
            _ => false,
        }
    }

    fn permissions(&self) -> bool {
        match self {
            Self::PermissionDenied | Self::ReadOnly | Self::SqliteAccess(_) => true,
            Self::Postgres(code) => matches!(code.as_str(), "42501" | "25006"),
            _ => false,
        }
    }

    fn failure(&self, step: &str) -> String {
        let message = format!("{step} ({}).", self.diagnostic());
        if self.permissions() {
            format!("{message} Check database write permissions.")
        } else {
            message
        }
    }

    // Never echo connection strings, paths, or values from a database error.
    fn diagnostic(&self) -> String {
        match self {
            Self::Busy => "SQLITE_BUSY (5)".into(),
            Self::Locked => "SQLITE_LOCKED (6)".into(),
            Self::ReadOnly => "SQLITE_READONLY (8)".into(),
            Self::SqliteAccess(code) if code & 0xff == 3 => format!("SQLITE_PERM ({code})"),
            Self::SqliteAccess(code) => format!("SQLITE_CANTOPEN ({code})"),
            Self::Postgres(code) => format!("PostgreSQL {code}"),
            Self::OtherSchemas(_) => "OtherSchemas".into(),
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
    run_step(step, run)
        .await
        .map_err(|error| error.failure(step))
}

/// Preserve best-effort startup checks on unrelated failures.
pub async fn optional_viewer_startup<T, E: Into<Error>>(
    step: &str,
    run: impl AsyncFnMut() -> Result<T, E>,
) -> Result<Option<T>, String> {
    match run_step(step, run).await {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.permissions() => Err(error.failure(step)),
        Err(error) => {
            eprintln!("warning: {}", error.failure(step));
            Ok(None)
        }
    }
}

async fn run_step<T, E: Into<Error>>(
    step: &str,
    mut run: impl AsyncFnMut() -> Result<T, E>,
) -> crate::Result<T> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(250);
    let mut pending = None::<String>;
    let report = |kind: &str| {
        eprintln!(
            "Waiting for the backup to finish the database migration… ({}s elapsed, {step}: {kind})",
            start.elapsed().as_secs()
        );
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
                        None => eprintln!(
                            "Viewer startup pending ({}s elapsed, {step}: database operation in progress)",
                            start.elapsed().as_secs()
                        ),
                    },
                }
            }
        };
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error.into().startup_kind(),
        };
        if !error.contention() {
            return Err(error);
        }
        let detail = error.diagnostic();
        report(&detail);
        pending = Some(detail);
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}
