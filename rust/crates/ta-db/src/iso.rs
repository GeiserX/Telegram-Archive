// SPDX-License-Identifier: GPL-3.0-or-later
//! The ISO 8601 forms that 9.x accepts from a request.
use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Weekday};

/// Read a time as 9.x does (`datetime.fromisoformat` of Python 3.15): basic
/// and extended forms, week dates, any character between date and time, hour
/// 24 and offsets with or without a colon. The result is UTC; a time without
/// a zone is UTC already. `None` for a form that 9.x refuses.
pub fn parse_iso(text: &str) -> Option<NaiveDateTime> {
    let text = text.replace('Z', "+00:00");
    let bytes = text.as_bytes();
    let end = date_end(bytes)?;
    let mut at = date(bytes.get(..end)?)?.and_time(Default::default());
    if bytes.len() > end {
        let mut rest = text.get(end..)?.chars();
        rest.next();
        let rest = rest.as_str().as_bytes();
        let zone = rest.iter().position(|b| matches!(b, b'+' | b'-'));
        let (time, offset) = match zone {
            Some(i) => (&rest[..i], Some((rest[i], &rest[i + 1..]))),
            None => (rest, None),
        };
        at = at.checked_add_signed(clock(time, offset.is_some(), 24)?)?;
        if let Some((sign, offset)) = offset {
            let offset = clock(offset, false, 23)?;
            at = at.checked_add_signed(if sign == b'-' { offset } else { -offset })?;
        }
    }
    (1..=9999).contains(&at.year()).then_some(at)
}

fn number(digits: &[u8]) -> Option<u32> {
    digits.iter().try_fold(0, |n, b| {
        b.is_ascii_digit().then(|| n * 10 + u32::from(b - b'0'))
    })
}

/// Where the date ends. Only its length tells `YYYYWww` from `YYYYWwwD`.
fn date_end(text: &[u8]) -> Option<usize> {
    let digit = |b: &u8| b.is_ascii_digit();
    Some(match (text.len(), text.get(4)?, text.get(5)?) {
        (..=6, ..) => return None,
        (7, ..) => 7,
        (_, b'-', b'W') => match text.get(8) {
            Some(b'-') if text.len() == 9 => return None,
            Some(b'-') if !text.get(10).is_some_and(digit) => 10,
            _ => 8,
        },
        (_, b'-', _) => 10,
        (_, b'W', _) => match 7 + text[7..].iter().take_while(|b| digit(b)).count() {
            end @ 7..=8 => end,
            end if end % 2 == 0 => 7,
            _ => 8,
        },
        _ => 8,
    })
}

fn date(text: &[u8]) -> Option<NaiveDate> {
    let year = number(text.get(..4)?)? as i32;
    let (dash, rest) = match &text[4..] {
        [b'-', rest @ ..] => (true, rest),
        rest => (false, rest),
    };
    let week = rest.first() == Some(&b'W');
    let rest = &rest[usize::from(week)..];
    let (first, rest) = (number(rest.get(..2)?)?, &rest[2..]);
    let second = match rest {
        [] if week => &b"1"[..],
        [b'-', rest @ ..] if dash => rest,
        _ if dash => return None,
        rest => rest,
    };
    if year == 0 || second.len() != if week { 1 } else { 2 } {
        return None;
    }
    let second = number(second)?;
    if week {
        let day = Weekday::try_from(u8::try_from(second.checked_sub(1)?).ok()?).ok()?;
        NaiveDate::from_isoywd_opt(year, first, day)
    } else {
        NaiveDate::from_ymd_opt(year, first, second)
    }
}

/// `HH[[:]MM[[:]SS[(.|,)f+]]]`. In front of a zone Python lets one more
/// character pass, and any after six digits of a fraction.
fn clock(text: &[u8], zone: bool, last_hour: u32) -> Option<TimeDelta> {
    let mut parts = [0; 3];
    let (mut rest, mut micros, mut colons) = (text, 0, false);
    for (i, part) in parts.iter_mut().enumerate() {
        *part = number(rest.get(..2)?)?;
        rest = &rest[2..];
        colons |= i == 0 && rest.first() == Some(&b':');
        match rest {
            [] => break,
            [last] if zone && !matches!(last, b'.' | b',') => break,
            [b':', more @ ..] if colons && i < 2 => rest = more,
            [first, ..] if i < 2 => {
                if colons || matches!(first, b'.' | b',') {
                    return None;
                }
            }
            // Without colons a fraction may follow without its mark.
            [first, more @ ..] => {
                let fraction = match first {
                    b'.' | b',' => more,
                    _ if colons => return None,
                    _ => rest,
                };
                let digits = fraction.len().min(6);
                micros = number(&fraction[..digits])? * 10_u32.pow(6 - digits as u32);
                if digits == 0 || !zone && !fraction.iter().all(u8::is_ascii_digit) {
                    return None;
                }
            }
        }
    }
    let [hours, minutes, seconds] = parts;
    let midnight = (minutes, seconds, micros) == (0, 0, 0);
    if hours > last_hour || hours == 24 && !midnight || minutes > 59 || seconds > 59 {
        return None;
    }
    let seconds = i64::from(hours * 3600 + minutes * 60 + seconds);
    Some(TimeDelta::seconds(seconds) + TimeDelta::microseconds(micros.into()))
}

/// Made with the code of 9.16.0 on the Python 3.15 of its image. The viewer
/// crates read the same table for each route that takes a time.
#[test]
fn every_form_of_the_table_reads_as_in_9x() {
    let more = std::env::var("TA_TEST_ISO_FORMS")
        .map(|path| std::fs::read_to_string(path).unwrap())
        .unwrap_or_default();
    let table = include_str!("../tests/iso_forms.tsv");
    let mut wrong = Vec::new();
    for line in table.lines().chain(more.lines()) {
        let (form, expected) = line.rsplit_once('\t').unwrap();
        let read = parse_iso(form).map(|at| at.format("%FT%T%.f").to_string());
        let expected = (expected != "refused").then(|| {
            let at: NaiveDateTime = expected.parse().unwrap();
            at.format("%FT%T%.f").to_string()
        });
        if read != expected {
            wrong.push(format!("{form:?}: {read:?}, 9.x: {expected:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong: {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(30)]
    );
}
