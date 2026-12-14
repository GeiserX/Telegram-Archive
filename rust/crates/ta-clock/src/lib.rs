//! UTC wall clock shared by archive records and viewer responses.
//! Only the differential test build accepts a fixed timestamp. Monotonic
//! timeouts and backoff always use the runtime clock.
use chrono::{DateTime, Timelike, Utc};

pub fn now() -> DateTime<Utc> {
    #[cfg(feature = "fixture")]
    if let Ok(epoch) = std::env::var("PARITY_EPOCH") {
        return DateTime::from_timestamp(epoch.parse().expect("invalid fixture time"), 0)
            .expect("unsupported fixture time");
    }
    Utc::now()
}

/// The one v10 API form of an instant: `YYYY-MM-DDTHH:MM:SS[.ffffff]Z`.
/// The fraction has six digits and is left out when the microseconds are zero,
/// as Python's `isoformat()` writes it. Precision below a microsecond is cut.
/// Do not use `SecondsFormat::AutoSi`: it writes `.500` where v10 writes `.500000`.
pub fn canonical(value: DateTime<Utc>) -> String {
    let mut text = value.format("%Y-%m-%dT%H:%M:%S").to_string();
    // A leap second carries 1_000_000_000 or more nanoseconds; keep the field in range.
    let micros = (value.nanosecond() % 1_000_000_000) / 1_000;
    if micros != 0 {
        text.push_str(&format!(".{micros:06}"));
    }
    text.push('Z');
    text
}

#[cfg(test)]
mod tests {
    use super::canonical;
    use chrono::{DateTime, NaiveDate};

    fn at(micro: u32, nano: u32) -> DateTime<chrono::Utc> {
        NaiveDate::from_ymd_opt(2026, 1, 2)
            .and_then(|d| d.and_hms_nano_opt(3, 4, 5, micro * 1_000 + nano))
            .unwrap()
            .and_utc()
    }

    #[test]
    fn canonical_matches_python_isoformat_in_utc_with_z() {
        assert_eq!(canonical(at(0, 0)), "2026-01-02T03:04:05Z");
        assert_eq!(canonical(at(500_000, 0)), "2026-01-02T03:04:05.500000Z");
        assert_eq!(canonical(at(250, 999)), "2026-01-02T03:04:05.000250Z");
        assert_eq!(canonical(at(0, 999)), "2026-01-02T03:04:05Z");
    }
}
