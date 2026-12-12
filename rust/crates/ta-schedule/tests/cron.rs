use chrono::{DateTime, Duration, Utc};
use ta_schedule::{Tz, cron::*};

fn utc(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

#[test]
fn apscheduler_sequences() {
    for line in include_str!("apscheduler.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        let fields: Vec<_> = line.split('|').collect();
        let trigger = Cron::parse(fields[2], fields[0].parse().unwrap()).unwrap();
        let mut next = trigger.next_at_or_after(utc(fields[1]));
        for expected in fields[3].split_whitespace() {
            assert_eq!(next, Some(utc(expected)), "{line}");
            next = trigger.after(next.unwrap());
        }
    }
}

#[test]
fn parser_bounds() {
    for s in [
        "",
        "* * * *",
        "0 0 * * * *",
        "60 * * * *",
        "1-1/1 0 * * *",
        "0-0/0 0 * * *",
        "0-0/60 0 * * *",
        "* 24 * * *",
        "0 0 0 * *",
        "0 0 * 13 *",
        "0 0 * * 7",
        "0 0 * * fri-mon",
        "0 0 * junk *",
        "1,,2 * * * *",
        "*/0 * * * *",
        "*/60 * * * *",
        "10-12/3 * * * *",
        "59/2 * * * *",
        "0 0 * * 0-1/2",
        "0 0 1st mon * *",
    ] {
        assert!(Cron::parse(s, Tz::UTC).is_err(), "{s}");
    }
}

#[test]
fn lookbacks_and_capture_mode() {
    let now = utc("2026-01-15T07:30:00Z");
    let fires = |s| Cron::parse(s, Tz::UTC).unwrap().previous_fire_times(now, 2);
    assert_eq!(fires("* * * * *"), [now - Duration::minutes(1), now]);
    assert_eq!(
        fires("0 */6 * * *"),
        [utc("2026-01-15T00:00:00Z"), utc("2026-01-15T06:00:00Z")]
    );
    assert_eq!(
        fires("0 0 1 1 *"),
        [utc("2025-01-01T00:00:00Z"), utc("2026-01-01T00:00:00Z")]
    );
    assert!(fires("0 0 31 2 *").is_empty());
    assert_eq!(
        capture_mode_lines("0 */6 * * *", true, now, Tz::UTC).len(),
        1
    );
    assert_eq!(capture_mode_lines("invalid", true, now, Tz::UTC).len(), 1);
    assert!(capture_mode_lines("0 * * * *", true, now, Tz::UTC)[1].contains("24 times"));
    assert!(capture_mode_lines("0 * * * *", false, now, Tz::UTC)[0].contains("scheduled only"));
}

#[test]
fn dst_day_counts_and_monotonic_history() {
    let madrid = Tz::Europe__Madrid;
    for (s, fall, spring) in [
        ("0 * * * *", 24, 24),
        ("0 2 * * *", 2, 1),
        ("30 2 * * *", 2, 1),
        ("0 3 * * *", 1, 1),
        ("* * * * *", 1440, 1440),
    ] {
        let t = Cron::parse(s, madrid).unwrap();
        assert_eq!(t.fires_in_next_day(utc("2026-10-24T10:00:00Z")), fall);
        assert_eq!(t.fires_in_next_day(utc("2026-03-28T11:00:00Z")), spring);
    }
    let t = Cron::parse("30 2 * * *", madrid).unwrap();
    assert_eq!(
        t.previous_fire_times(utc("2026-10-25T02:30:00Z"), 2),
        [utc("2026-10-25T00:30:00Z"), utc("2026-10-25T01:30:00Z")]
    );
}
