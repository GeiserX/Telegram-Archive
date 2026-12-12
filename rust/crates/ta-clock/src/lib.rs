//! UTC wall clock shared by archive records and viewer responses.
//! Only the differential test build accepts a fixed timestamp. Monotonic
//! timeouts and backoff always use the runtime clock.
use chrono::{DateTime, Utc};

pub fn now() -> DateTime<Utc> {
    #[cfg(feature = "fixture")]
    if let Ok(epoch) = std::env::var("PARITY_EPOCH") {
        return DateTime::from_timestamp(epoch.parse().expect("invalid fixture time"), 0)
            .expect("unsupported fixture time");
    }
    Utc::now()
}
