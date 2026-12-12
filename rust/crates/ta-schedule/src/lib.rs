//! Offline-capable scheduling and operator health for Telegram Archive.
//! All instants at the API boundary are UTC. Only cron operates in wall time.
//!
//! Parse the configured expression once with [cron::Cron::parse] and the
//! deployment's [cron::local_timezone] or an explicit [Tz]. Implement
//! [runtime::BackupJobs] with an ordered set of shared client handles.
//! Configuration indexes start at one. Resolve each authenticated identity
//! through storage before passing its [runtime::Account] to a scoped job.
//! Drive [runtime::run_forever] with a clock and a termination future.
//!
//! For the viewer, serialize [status::collect_status] directly. The CLI also
//! calls [status::health_problems] with the configured account count (zero
//! when listeners are disabled) and renders [status::Report] or
//! [status::format_status]. The caller owns the adapter's lifetime.
pub mod cron;
pub mod runtime;
pub mod status;

pub use chrono_tz::Tz;
