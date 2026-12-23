use super::{Error, Result};
use std::time::Duration;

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
    };

    fn delay(self, failure: u32, minimum: Option<Duration>, random: u32) -> Duration {
        if let Some(wait) = minimum
            && !self.short_wait.is_zero()
            && wait <= self.short_wait
        {
            return wait.max(Duration::from_secs(1));
        }
        let exponent = failure.min(128) as i32;
        let seconds =
            (self.base.as_secs_f64() * 2.0_f64.powi(exponent)).min(self.cap.as_secs_f64());
        let backoff = Duration::try_from_secs_f64(seconds).unwrap_or(self.cap);
        let wait = minimum.unwrap_or_default().max(backoff);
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
        backoff: Backoff::FIXED,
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

    /// Snapshot the process settings once per client. Explicit policies can still
    /// override the attempt count and wait ceiling for deferred background work.
    pub fn from_env() -> Self {
        Self::parse(|key| ta_config::environment::var(key).ok())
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
        Self {
            retries: integer("MAX_FLOOD_RETRIES", 5).min(u64::from(u32::MAX)) as u32,
            max_wait: Duration::from_secs(integer("MAX_FLOOD_WAIT_SECONDS", 3600)),
            backoff: Backoff {
                base: seconds("BACKOFF_MIN_SECONDS", Backoff::FIXED.base),
                cap: seconds("BACKOFF_MAX_SECONDS", Backoff::FIXED.cap),
                jitter: true,
                short_wait: Duration::ZERO,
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

    pub(super) async fn wait(self, failure: u32, error: Error) -> Result<()> {
        if failure >= self.retries {
            return Err(error);
        }
        let minimum = match error {
            Error::Flood { seconds, .. }
                // A wait of 0 counts as 1, as in 9.x's Telethon.
                if Duration::from_secs(seconds.max(1).into()) <= self.max_wait =>
            {
                Some(Duration::from_secs(seconds.into()))
            }
            // Repeat a failed read under the same budget as a disconnect.
            // Non-replayable operations use ONCE, which returns above.
            Error::Disconnected
            | Error::Rpc {
                code: 500..=599 | -503,
                ..
            } => None,
            _ => return Err(error),
        };
        let duration = self.pause(failure, minimum);
        let Some(deadline) = tokio::time::Instant::now().checked_add(duration) else {
            return Err(error);
        };
        tokio::time::sleep_until(deadline).await;
        Ok(())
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
        assert!(p.wait(0, flood(4)).await.is_err());
        assert!(p.wait(1, Error::Disconnected).await.is_err());
        assert!(
            Retry::parse(|_| Some("0".into()))
                .wait(0, Error::Disconnected)
                .await
                .is_err()
        );
        assert!(start.elapsed().is_zero());
        let none = Retry {
            max_wait: Duration::ZERO,
            ..p
        };
        assert!(none.wait(0, flood(0)).await.is_err());
        assert!(start.elapsed().is_zero());
        p.wait(0, flood(3)).await.unwrap();
        assert!((Duration::from_millis(3500)..=Duration::from_secs(5)).contains(&start.elapsed()));
    }
}
