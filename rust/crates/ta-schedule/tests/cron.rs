use chrono::{DateTime, Duration, Utc};
use ta_schedule::{Tz, cron::*};

fn utc(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

/// The content of a zone file.
fn rules(name: &str) -> &'static [u8] {
    jiff_tzdb::get(name).unwrap().1
}

/// The zone of a system without TZ that has this content in /etc/localtime.
fn mounted(rules: &[u8]) -> Zone {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), rules).unwrap();
    Zone::local(None, file.path()).unwrap()
}

/// The first run of `schedule` from an instant on.
fn first(schedule: &str, zone: Zone, from: &str) -> DateTime<Utc> {
    let cron = Cron::parse(schedule, zone).unwrap();
    cron.next_at_or_after(utc(from)).unwrap()
}

#[test]
fn without_tz_the_content_of_the_zone_file_counts() {
    let (winter, summer) = ("2026-01-15T00:00:00Z", "2026-07-15T00:00:00Z");
    let three = |zone: &Zone, from| first("0 3 * * *", zone.clone(), from);
    let madrid = rules("Europe/Madrid");
    let replaced = |from: &str, to: &str| {
        let text: String = madrid.iter().map(|&b| char::from(b)).collect();
        assert!(text.contains(from));
        let bytes: Vec<u8> = text.replace(from, to).chars().map(|c| c as u8).collect();
        assert_eq!(bytes.len(), madrid.len());
        bytes
    };
    // A file from another build has other bytes for the same rules.
    for content in [madrid.to_vec(), replaced("CET", "XYZ")] {
        let zone = mounted(&content);
        assert_eq!(three(&zone, winter), utc("2026-01-15T02:00:00Z"));
        assert_eq!(three(&zone, summer), utc("2026-07-15T01:00:00Z"));
    }
    // Rules that no known zone has: summer time starts in June.
    let own = mounted(&replaced(",M3.5.0,", ",M6.5.0,"));
    assert_eq!(
        three(&own, "2045-05-15T00:00:00Z"),
        utc("2045-05-15T02:00:00Z")
    );
    assert_eq!(
        three(&own, "2045-07-15T00:00:00Z"),
        utc("2045-07-15T01:00:00Z")
    );
}

#[test]
fn tz_wins_and_a_missing_or_broken_file_is_not_silent() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("localtime");
    let new_york = |zone: Zone| {
        let run = first("0 3 * * *", zone, "2026-01-15T00:00:00Z");
        assert_eq!(run, utc("2026-01-15T08:00:00Z"));
    };
    // No file: the name of the system's zone, as before.
    let name = iana_time_zone::get_timezone()
        .ok()
        .and_then(|n| n.parse::<Tz>().ok());
    match (Zone::local(None, &file), name) {
        (Ok(Zone::Named(zone)), Some(name)) => assert_eq!(zone, name),
        (Err(CronError::TimeZone), None) => {}
        other => panic!("{other:?}"),
    }
    new_york(Zone::local(Some("America/New_York"), &file).unwrap());
    std::fs::write(&file, rules("Europe/Madrid")).unwrap();
    new_york(Zone::local(Some(":America/New_York"), &file).unwrap());
    assert!(matches!(Zone::local(Some(""), &file), Ok(Zone::File(_))));
    assert!(Zone::local(Some("Nowhere/None"), &file).is_err());
    std::fs::write(&file, "not a zone file").unwrap();
    assert!(Zone::local(None, &file).is_err());
}

#[cfg(unix)]
#[test]
fn tz_can_be_the_full_path_of_a_zone_file() {
    let folder = tempfile::tempdir().unwrap();
    let (file, other) = (folder.path().join("Madrid"), folder.path().join("other"));
    std::fs::write(&file, rules("Europe/Madrid")).unwrap();
    std::fs::write(&other, rules("America/New_York")).unwrap();
    let path = file.to_str().unwrap();
    for tz in [path.to_owned(), format!(":{path}")] {
        let zone = Zone::local(Some(&tz), &other).unwrap();
        let run = first("0 3 * * *", zone, "2026-01-15T00:00:00Z");
        assert_eq!(run, utc("2026-01-15T02:00:00Z"), "{tz}");
    }
    let missing = folder.path().join("missing");
    assert!(Zone::local(missing.to_str(), &other).is_err());
}

#[test]
fn apscheduler_sequences() {
    for line in include_str!("apscheduler.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        let fields: Vec<_> = line.split('|').collect();
        let named = Zone::Named(fields[0].parse().unwrap());
        // The same rules from a file, as without TZ.
        for zone in [named, mounted(rules(fields[0]))] {
            let trigger = Cron::parse(fields[2], zone).unwrap();
            let mut next = trigger.next_at_or_after(utc(fields[1]));
            for expected in fields[3].split_whitespace() {
                assert_eq!(next, Some(utc(expected)), "{line}");
                next = trigger.after(next.unwrap());
            }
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
