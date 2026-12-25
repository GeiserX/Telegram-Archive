use super::{Error, Result};
use std::{cell::Cell, future::Future, sync::OnceLock, time::Duration};
use tokio::time::Instant;

#[derive(Clone, Copy, Debug)]
pub struct Retry {
    pub retries: u32,
    /// Reject a server wait above this ceiling before sleeping.
    pub max_wait: Duration,
    pub backoff: Backoff,
}

#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    base: Duration,
    cap: Duration,
    jitter: bool,
    pub(super) short_wait: Duration,
    /// MAX_FLOOD_WAIT_SECONDS. A policy can have a lower `max_wait`.
    limit: Duration,
    /// FLOOD_WAIT_LOG_THRESHOLD.
    log_from: u32,
    /// The caller of a single attempt reports its failure.
    silent: bool,
    /// The caller waits out a flood wait above `max_wait` and logs it.
    pub(super) hands_back: bool,
    /// What 9.x calls the fetch of a part of a file.
    pub(super) transfer: &'static str,
}

/// The request that a line names. No name may carry a peer.
#[derive(Clone, Copy, Debug)]
pub(super) enum Call {
    Named(&'static str),
    Request(&'static str),
    /// A page of the message history after this message ID.
    History(i32),
}

impl Call {
    pub(super) fn of<R>() -> Self {
        Self::Request(std::any::type_name::<R>())
    }

    fn name(self, transfer: &str) -> String {
        let path = match self {
            Self::Named(name) => return name.into(),
            Self::History(_) => return "iter_messages".into(),
            Self::Request(path) => path,
        };
        let name = path.split('<').next().unwrap_or(path);
        let name = name.rsplit("::").next().unwrap_or(name);
        if matches!(name, "GetFile" | "GetWebFile") {
            return transfer.into();
        }
        let mut words = String::new();
        for c in name.chars() {
            if c.is_ascii_uppercase() && !words.is_empty() {
                words.push('_');
            }
            words.push(c.to_ascii_lowercase());
        }
        words
    }
}

/// A line under the logger that the call has in 9.x.
macro_rules! say {
    ($attempts:expr, $level:ident, $($arg:tt)*) => {
        ta_say::log_line(ta_say::Level::$level, $attempts.logger(), format_args!($($arg)*))
    };
}

/// The failed attempts of one call.
pub(super) struct Attempts {
    retry: Retry,
    call: Call,
    failures: u32,
    down: bool,
    /// Why the connection of the last attempt was lost.
    cause: Option<String>,
}

tokio::task_local! {
    /// The end of the last wait of each kind that the parts of one file logged.
    static LOGGED: Cell<[Option<Instant>; 3]>;
}

/// The parts of one file wait at the same time. Log that wait once.
pub(super) async fn together<T>(parts: impl Future<Output = T>) -> T {
    LOGGED.scope(Cell::new([None; 3]), parts).await
}

fn already_logged(error: &Error, lost: bool, end: Instant) -> bool {
    // A line about one kind of wait must not hide another kind.
    let kind = match error {
        Error::Flood { .. } => 0,
        _ if lost => 1,
        _ => 2,
    };
    LOGGED
        .try_with(|logged| {
            let mut ends = logged.get();
            // The jitter of two equal waits differs by less than two seconds.
            let same = ends[kind]
                .is_some_and(|last| Instant::now() < last && end <= last + Duration::from_secs(2));
            if !same {
                ends[kind] = Some(end);
                logged.set(ends);
            }
            same
        })
        .unwrap_or(false)
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            retries: 5,
            max_wait: Duration::from_secs(3600),
            backoff: Backoff::FIXED,
        }
    }
}

impl Backoff {
    const FIXED: Self = Self {
        base: Duration::from_secs(2),
        cap: Duration::from_secs(300),
        jitter: false,
        short_wait: Duration::ZERO,
        limit: Duration::from_secs(3600),
        log_from: 10,
        silent: false,
        hands_back: false,
        transfer: "download_media",
    };

    /// The exponential part of a pause.
    fn step(self, failure: u32) -> Duration {
        let exponent = failure.min(128) as i32;
        let seconds =
            (self.base.as_secs_f64() * 2.0_f64.powi(exponent)).min(self.cap.as_secs_f64());
        Duration::try_from_secs_f64(seconds).unwrap_or(self.cap)
    }

    fn is_short(self, wait: Duration) -> bool {
        !self.short_wait.is_zero() && wait <= self.short_wait
    }

    fn delay(self, failure: u32, minimum: Option<Duration>, random: u32) -> Duration {
        if let Some(wait) = minimum
            && self.is_short(wait)
        {
            return wait.max(Duration::from_secs(1));
        }
        let wait = minimum.unwrap_or_default().max(self.step(failure));
        if !self.jitter {
            return wait;
        }
        let width = if minimum.is_some() { 1.5 } else { 1.0 };
        wait.saturating_add(Duration::from_secs_f64(
            0.5 + width * f64::from(random) / f64::from(u32::MAX),
        ))
    }
}

impl Retry {
    pub const ONCE: Self = Self {
        retries: 0,
        max_wait: Duration::ZERO,
        backoff: Backoff {
            silent: true,
            ..Backoff::FIXED
        },
    };

    /// A short fixed wait between the attempts.
    #[cfg(test)]
    pub(crate) fn quick(retries: u32, wait: Duration) -> Self {
        let backoff = Backoff {
            base: wait,
            cap: wait,
            ..Backoff::FIXED
        };
        Self {
            retries,
            max_wait: wait,
            backoff,
        }
    }

    /// The settings of the process, read once as in 9.x. Explicit policies can still
    /// override the attempt count and wait ceiling for deferred background work.
    pub fn from_env() -> Self {
        static READ: OnceLock<Retry> = OnceLock::new();
        *READ.get_or_init(|| Self::parse(|key| ta_config::environment::var(key).ok()))
    }

    fn parse(get: impl Fn(&str) -> Option<String>) -> Self {
        let integer = |key, fallback: i64| {
            let value = match get(key) {
                Some(raw) if !raw.trim().is_empty() => match raw.trim().parse::<i64>() {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        ta_say::say!(
                            Warn,
                            "connection",
                            "Invalid {key}, using default={fallback}"
                        );
                        fallback
                    }
                },
                _ => fallback,
            };
            value.max(0) as u64
        };
        let seconds = |key, fallback: Duration| match get(key) {
            Some(raw) if !raw.trim().is_empty() => match ta_config::parse_backoff_seconds(&raw) {
                Some(parsed) => parsed,
                None => {
                    ta_say::say!(
                        Warn,
                        "connection",
                        "Invalid {key}, using default={:.1}",
                        fallback.as_secs_f64()
                    );
                    fallback
                }
            },
            _ => fallback,
        };
        let log_from = get("FLOOD_WAIT_LOG_THRESHOLD");
        let log_from = log_from.map_or(Some(10), |raw| raw.trim().parse::<i64>().ok());
        if log_from.is_none() {
            let text = "Invalid FLOOD_WAIT_LOG_THRESHOLD, using default=10";
            ta_say::say!(Warn, "telegram_backup", "{text}");
        }
        let limit = Duration::from_secs(integer("MAX_FLOOD_WAIT_SECONDS", 3600));
        Self {
            retries: integer("MAX_FLOOD_RETRIES", 5).min(u64::from(u32::MAX)) as u32,
            max_wait: limit,
            backoff: Backoff {
                base: seconds("BACKOFF_MIN_SECONDS", Backoff::FIXED.base),
                cap: seconds("BACKOFF_MAX_SECONDS", Backoff::FIXED.cap),
                jitter: true,
                limit,
                log_from: log_from.unwrap_or(10).clamp(0, u32::MAX.into()) as u32,
                ..Backoff::FIXED
            },
        }
    }

    /// The pause after a flood wait, for a caller that schedules its own next
    /// attempt. `failure` counts the attempts that failed before this one.
    pub fn after_flood(&self, failure: u32, seconds: u32) -> Duration {
        self.pause(failure, Some(Duration::from_secs(seconds.into())))
    }

    fn pause(&self, failure: u32, minimum: Option<Duration>) -> Duration {
        let mut bytes = [0; 4];
        if self.backoff.jitter {
            // A missing jitter source must not drop a server-mandated wait.
            let _ = getrandom::fill(&mut bytes);
        }
        self.backoff
            .delay(failure, minimum, u32::from_ne_bytes(bytes))
    }

    pub(super) fn attempts(self, call: Call) -> Attempts {
        Attempts {
            retry: self,
            call,
            failures: 0,
            down: false,
            cause: None,
        }
    }

    /// Log the pause that `after_flood` gave for a call which the caller
    /// repeats, or that the caller gives up.
    pub fn log_flood(&self, call: &'static str, failure: u32, seconds: u32, pause: Duration) {
        let mut attempts = self.attempts(Call::Named(call));
        attempts.failures = failure;
        if failure >= self.retries || Duration::from_secs(seconds.into()) > self.max_wait {
            let premium = false;
            attempts.log_end(&Error::Flood { seconds, premium });
        } else {
            attempts.log_flood(seconds, pause);
        }
    }
}

impl Attempts {
    /// Name the cause of the failure that is given to `wait` next.
    pub(super) fn because(&mut self, cause: Option<String>) {
        self.cause = cause;
    }

    fn reason(&self, error: &Error) -> String {
        match (&self.cause, error) {
            (Some(cause), Error::Disconnected) => format!("{}: {cause}", error.describe()),
            _ => error.describe(),
        }
    }

    /// Sleep before the next attempt, or return the error when there is none.
    /// `lost` tells a broken connection from a missing answer.
    pub(super) async fn wait(&mut self, error: Error, lost: bool) -> Result<()> {
        let retry = self.retry;
        let minimum = match error {
            Error::Flood { seconds, .. } => Some(Duration::from_secs(seconds.into())),
            // Repeat a failed read under the same budget as a disconnect.
            // Non-replayable operations use ONCE, which has no second attempt.
            Error::Disconnected
            | Error::Rpc {
                code: 500..=599 | -503,
                ..
            } => None,
            _ => return Err(error),
        };
        // A wait of 0 counts as 1, as in 9.x's Telethon.
        let long = minimum.is_some_and(|wait| wait.max(Duration::from_secs(1)) > retry.max_wait);
        if self.failures >= retry.retries || long {
            if !(long && retry.backoff.hands_back) {
                self.log_end(&error);
            }
            return Err(error);
        }
        let duration = retry.pause(self.failures, minimum);
        let Some(deadline) = Instant::now().checked_add(duration) else {
            return Err(error);
        };
        // A short wait has no line, so it cannot stand for the wait of another part.
        let short = minimum.is_some_and(|wait| retry.backoff.is_short(wait));
        let logged = !retry.backoff.silent && !short && already_logged(&error, lost, deadline);
        match error {
            _ if logged => {}
            Error::Flood { seconds, .. } => self.log_flood(seconds, duration),
            _ => self.log_transient(&error, lost, duration),
        }
        tokio::time::sleep_until(deadline).await;
        self.failures += 1;
        if lost && !self.down && !logged && !retry.backoff.silent {
            self.down = true;
            // The next request opens the new connection.
            say!(
                self,
                Warn,
                "Connection is down — reconnecting before retrying {}",
                self.name()
            );
        }
        Ok(())
    }

    /// Telegram answered.
    pub(super) fn answered(&mut self) {
        if std::mem::take(&mut self.down) {
            say!(
                self,
                Info,
                "Reconnected to Telegram before retrying {}",
                self.name()
            );
        }
    }

    fn name(&self) -> String {
        self.call.name(self.retry.backoff.transfer)
    }

    /// 9.x asks who the account is in connection.py.
    fn logger(&self) -> &'static str {
        match self.call {
            Call::Named("get_me") => "telegram_archive.connection",
            _ => "telegram_archive.telegram_backup",
        }
    }

    fn log_flood(&self, seconds: u32, sleep: Duration) {
        let Backoff {
            log_from, silent, ..
        } = self.retry.backoff;
        let wait = Duration::from_secs(seconds.into());
        if silent || self.retry.backoff.is_short(wait) {
            return;
        }
        let step = self.retry.backoff.step(self.failures);
        let jitter = sleep.saturating_sub(wait.max(step)).as_secs_f64();
        let (sleep, step) = (sleep.as_secs_f64(), step.as_secs_f64());
        let (retry, retries) = (self.failures + 1, self.retry.retries);
        let times = format_args!("wait={seconds}s, backoff={step:.0}s, jitter={jitter:.2}s");
        match self.call {
            Call::History(_) if seconds < log_from && self.failures == 0 => {}
            Call::History(last) => say!(
                self,
                Warn,
                "FloodWait: sleeping {sleep:.2}s ({times}) before resuming (last_msg_id={last}, retry={retry}/{retries})"
            ),
            _ => say!(
                self,
                Warn,
                "FloodWait: sleeping {sleep:.2}s ({times}) before retrying {} (retry={retry}/{retries})",
                self.name()
            ),
        }
    }

    fn log_transient(&self, error: &Error, lost: bool, sleep: Duration) {
        if self.retry.backoff.silent {
            return;
        }
        let class = match error {
            Error::Rpc { code: -503, .. } => "TimedOutError",
            Error::Rpc { .. } => "ServerError",
            _ if lost => "ConnectionError",
            _ => "TimeoutError",
        };
        let sleep = sleep.as_secs_f64();
        let reason = self.reason(error);
        let (retry, retries) = (self.failures + 1, self.retry.retries);
        match self.call {
            Call::History(_) => say!(
                self,
                Warn,
                "Transient Error ({class}): sleeping {sleep:.2}s before resuming iteration (retry={retry}/{retries}): {reason}"
            ),
            _ => say!(
                self,
                Warn,
                "Transient Error ({class}): sleeping {sleep:.2}s before retrying {} (retry={retry}/{retries}): {reason}",
                self.name()
            ),
        }
    }

    fn log_end(&self, error: &Error) {
        let Retry {
            retries,
            max_wait,
            backoff,
        } = self.retry;
        if backoff.silent {
            return;
        }
        let spent = self.failures >= retries;
        let name = self.name();
        let reason = self.reason(error);
        match (error, self.call) {
            (Error::Flood { .. }, Call::History(last)) if spent => say!(
                self,
                Error,
                "FloodWait: exceeded {retries} retries without progress, giving up (last_msg_id={last})"
            ),
            (Error::Flood { .. }, _) if spent => say!(
                self,
                Error,
                "FloodWait: exceeded {retries} retries on {name}, giving up"
            ),
            // A pass that leaves long waits to a later run, whatever the setting.
            (Error::Flood { seconds, .. }, _) if max_wait < backoff.limit => say!(
                self,
                Warn,
                "FloodWait: required wait {seconds}s exceeds the {}s that this pass waits on {name}, leaving it for later",
                max_wait.as_secs()
            ),
            (Error::Flood { seconds, .. }, Call::History(last)) => say!(
                self,
                Error,
                "FloodWait: required wait {seconds}s exceeds MAX_FLOOD_WAIT_SECONDS={}; aborting (last_msg_id={last})",
                max_wait.as_secs()
            ),
            (Error::Flood { seconds, .. }, _) => say!(
                self,
                Error,
                "FloodWait: required wait {seconds}s exceeds MAX_FLOOD_WAIT_SECONDS={} on {name}",
                max_wait.as_secs()
            ),
            (_, Call::History(_)) => say!(
                self,
                Error,
                "Transient Error: exceeded {retries} retries without progress while iterating, giving up: {reason}"
            ),
            _ => say!(
                self,
                Error,
                "Transient Error: exceeded {retries} retries on {name}, giving up: {reason}"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_backoff_caps_before_server_minimum_and_jitter() {
        let policy = Retry::parse(|key| match key {
            "BACKOFF_MIN_SECONDS" => Some(" 0.25 ".into()),
            "BACKOFF_MAX_SECONDS" => Some("1.75".into()),
            _ => None,
        });
        let b = policy.backoff;
        assert_eq!(b.delay(0, None, 0), Duration::from_millis(750));
        assert_eq!(b.delay(2, None, 0), Duration::from_millis(1500));
        assert_eq!(
            b.delay(u32::MAX, None, u32::MAX),
            Duration::from_millis(3250)
        );
        assert_eq!(
            b.delay(8, Some(Duration::from_secs(9)), u32::MAX),
            Duration::from_secs(11)
        );
    }

    #[test]
    fn invalid_numbers_fall_back_without_panicking() {
        let p = Retry::parse(|_| Some("NaN".into()));
        assert_eq!(p.retries, 5);
        assert_eq!(p.max_wait, Duration::from_secs(3600));
        assert_eq!(p.backoff.base, Duration::from_secs(2));
        assert_eq!(p.backoff.cap, Duration::from_secs(300));
    }

    #[test]
    fn the_log_threshold_comes_from_the_environment() {
        let read = |value: Option<&str>| {
            Retry::parse(|key| {
                (key == "FLOOD_WAIT_LOG_THRESHOLD").then(|| value.map(str::to_owned))?
            })
        };
        let logged = |policy: Retry, seconds| {
            let log = ta_say::capture();
            let pause = Duration::from_secs(20);
            policy.attempts(Call::History(1)).log_flood(seconds, pause);
            !log.take().is_empty()
        };
        assert!(!logged(read(None), 9) && logged(read(None), 10));
        assert!(!logged(read(Some("30")), 29) && logged(read(Some("30")), 30));
        assert!(logged(read(Some("0")), 0));
        let log = ta_say::capture();
        for value in ["ten", ""] {
            let policy = read(Some(value));
            let expected = [
                "WARNING - telegram_archive.telegram_backup - Invalid FLOOD_WAIT_LOG_THRESHOLD, using default=10",
            ];
            assert_eq!(log.take(), expected, "{value:?}");
            assert_eq!(policy.backoff.log_from, 10);
        }
    }

    #[test]
    fn a_server_error_with_free_text_keeps_only_its_code() {
        let log = ta_say::capture();
        for name in ["No room for Example Person", "EXAMPLE_PERSON"] {
            let error = Error::Rpc {
                code: 500,
                name: name.into(),
                value: None,
            };
            for call in [Call::History(1), Call::Named("get_me")] {
                let attempts = Retry::parse(|_| None).attempts(call);
                attempts.log_transient(&error, false, Duration::from_secs(2));
                attempts.log_end(&error);
            }
        }
        let lines = log.take();
        assert_eq!(lines.len(), 8, "{lines:?}");
        for line in lines {
            assert!(line.ends_with(": Telegram RPC 500"), "{line}");
        }
    }

    #[test]
    fn a_request_has_the_name_of_9x() {
        use crate::tl::functions as f;
        let name = |call: Call| call.name("download_media");
        assert_eq!(name(Call::of::<f::messages::GetDialogs>()), "get_dialogs");
        assert_eq!(name(Call::of::<f::upload::GetFile>()), "download_media");
        assert_eq!(name(Call::of::<f::users::GetFullUser>()), "get_full_user");
    }

    #[tokio::test(start_paused = true)]
    async fn configured_limits_apply_before_sleep_and_allow_exact_boundary() {
        let p = Retry::parse(|key| match key {
            "MAX_FLOOD_RETRIES" => Some("1".into()),
            "MAX_FLOOD_WAIT_SECONDS" => Some("3".into()),
            _ => None,
        });
        let flood = |seconds| Error::Flood {
            seconds,
            premium: false,
        };
        let start = tokio::time::Instant::now();
        let mut call = p.attempts(Call::Named("get_me"));
        assert!(call.wait(flood(4), false).await.is_err());
        call.failures = 1;
        assert!(call.wait(Error::Disconnected, true).await.is_err());
        assert!(
            Retry::parse(|_| Some("0".into()))
                .attempts(Call::Named("get_me"))
                .wait(Error::Disconnected, true)
                .await
                .is_err()
        );
        assert!(start.elapsed().is_zero());
        let none = Retry {
            max_wait: Duration::ZERO,
            ..p
        };
        let mut none = none.attempts(Call::Named("get_me"));
        assert!(none.wait(flood(0), false).await.is_err());
        assert!(start.elapsed().is_zero());
        call.failures = 0;
        call.wait(flood(3), false).await.unwrap();
        assert!((Duration::from_millis(3500)..=Duration::from_secs(5)).contains(&start.elapsed()));
    }
}
