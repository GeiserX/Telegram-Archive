//! UTC wall clock shared by archive records and viewer responses.
//! Only the differential test build accepts a fixed timestamp. Monotonic
//! timeouts and backoff always use the runtime clock.
use chrono::{DateTime, Utc};

// Only test builds carry a per-thread clock: the `test-clock` feature is
// enabled from [dev-dependencies] alone, so production `now` never reads it.
#[cfg(any(test, feature = "test-clock"))]
thread_local! {
    static FIXED: std::cell::Cell<Option<DateTime<Utc>>> = const { std::cell::Cell::new(None) };
}

pub fn now() -> DateTime<Utc> {
    #[cfg(any(test, feature = "test-clock"))]
    if let Some(at) = FIXED.get() {
        return at;
    }
    #[cfg(feature = "fixture")]
    if let Ok(epoch) = std::env::var("PARITY_EPOCH") {
        return DateTime::from_timestamp(epoch.parse().expect("invalid fixture time"), 0)
            .expect("unsupported fixture time");
    }
    Utc::now()
}

/// Fix [`now`] on the calling thread until the returned guard drops, even
/// when a test panics. Read the time on that thread: use a current-thread
/// runtime. Tests use it to hit an exact instant.
#[cfg(any(test, feature = "test-clock"))]
pub fn fix(at: DateTime<Utc>) -> FixedClock {
    FixedClock(FIXED.replace(Some(at)), std::marker::PhantomData)
}

/// Restores the clock that was in place before [`fix`]. It is neither Send
/// nor Sync: dropped on another thread, it would restore that thread's clock
/// and leave this one fixed.
#[cfg(any(test, feature = "test-clock"))]
#[must_use = "the clock returns to the previous clock when this guard drops"]
pub struct FixedClock(Option<DateTime<Utc>>, std::marker::PhantomData<*const ()>);

#[cfg(any(test, feature = "test-clock"))]
impl Drop for FixedClock {
    fn drop(&mut self) {
        FIXED.set(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{fix, now};
    use chrono::DateTime;

    #[test]
    fn a_test_that_panics_with_a_fixed_clock_leaves_the_real_clock() {
        let future = DateTime::from_timestamp(1_893_456_000, 0).unwrap();
        let failed = std::panic::catch_unwind(|| {
            let _clock = fix(future);
            assert_eq!(now(), future);
            panic!("a failing test");
        });
        assert!(failed.is_err());
        assert!(now() < future, "the clock stayed fixed at 2030");
    }

    #[test]
    fn a_nested_fix_restores_the_outer_one() {
        let outer = DateTime::from_timestamp(1_000, 0).unwrap();
        let inner = DateTime::from_timestamp(2_000, 0).unwrap();
        let _outer = fix(outer);
        {
            let _inner = fix(inner);
            assert_eq!(now(), inner);
        }
        assert_eq!(now(), outer);
    }
}
