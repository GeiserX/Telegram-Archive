// SPDX-License-Identifier: GPL-3.0-or-later
//! Rewrite the listed fields of one JSON payload in place.
//! The rules match `v10_shapes.py`: nulls stay null, absent keys stay absent,
//! and every value that is not listed is left alone, type and all.
use crate::manifest::{Field, Kind, Step};
use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, Offset,
    TimeZone, Utc,
};
use serde_json::Value;
use std::fmt::Write;

/// What one pass over a payload did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// At least one value was rewritten.
    pub changed: bool,
    /// Values a listed field held that v10 has no rule for. Each one was left as it was.
    /// Each entry starts with the value's path (`$[0].media`) and never holds the value.
    pub problems: Vec<String>,
}

/// Apply every field to `value`. The zone is the one the 9.x backup wrote
/// local-time values in; it is not used for any other kind.
pub fn apply<Z: TimeZone>(value: &mut Value, fields: &[Field], zone: &Z) -> Outcome {
    let mut outcome = Outcome::default();
    if !(value.is_object() || value.is_array()) {
        return outcome;
    }
    let mut trail = Vec::new();
    for field in fields {
        walk(
            value,
            &field.path,
            field.kind,
            zone,
            &mut trail,
            &mut outcome,
        );
        debug_assert!(trail.is_empty());
    }
    outcome
}

enum Crumb {
    Index(usize),
    Key(String),
}

fn render(trail: &[Crumb]) -> String {
    let mut out = String::from("$");
    for crumb in trail {
        match crumb {
            Crumb::Index(i) => {
                let _ = write!(out, "[{i}]");
            }
            Crumb::Key(key) => {
                let _ = write!(out, ".{key}");
            }
        }
    }
    out
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "list",
        Value::Object(_) => "object",
    }
}

fn walk<Z: TimeZone>(
    node: &mut Value,
    steps: &[Step],
    kind: Kind,
    zone: &Z,
    trail: &mut Vec<Crumb>,
    outcome: &mut Outcome,
) {
    let Some((step, rest)) = steps.split_first() else {
        return;
    };
    match (step, node) {
        (_, Value::Null) => {}
        (Step::Items, Value::Array(items)) => {
            for (i, item) in items.iter_mut().enumerate() {
                trail.push(Crumb::Index(i));
                leaf_or_walk(item, rest, kind, zone, trail, outcome);
                trail.pop();
            }
        }
        (Step::Values, Value::Object(map)) => {
            for (key, item) in map.iter_mut() {
                trail.push(Crumb::Key(key.clone()));
                leaf_or_walk(item, rest, kind, zone, trail, outcome);
                trail.pop();
            }
        }
        (Step::Key(key), Value::Object(map)) => {
            if let Some(item) = map.get_mut(*key) {
                trail.push(Crumb::Key((*key).to_owned()));
                leaf_or_walk(item, rest, kind, zone, trail, outcome);
                trail.pop();
            }
        }
        (step, other) => {
            let wanted = match step {
                Step::Items => "list",
                _ => "object",
            };
            outcome.problems.push(format!(
                "{}: expected {wanted}, found {}",
                render(trail),
                type_name(other)
            ));
        }
    }
}

fn leaf_or_walk<Z: TimeZone>(
    item: &mut Value,
    rest: &[Step],
    kind: Kind,
    zone: &Z,
    trail: &mut Vec<Crumb>,
    outcome: &mut Outcome,
) {
    if !rest.is_empty() {
        return walk(item, rest, kind, zone, trail, outcome);
    }
    match convert(item, kind, zone) {
        Ok(Some(new)) => {
            *item = new;
            outcome.changed = true;
        }
        Ok(None) => {}
        Err(reason) => outcome
            .problems
            .push(format!("{}: {reason}", render(trail))),
    }
}

/// `Ok(None)` when the value is already in its v10 form.
fn convert<Z: TimeZone>(value: &Value, kind: Kind, zone: &Z) -> Result<Option<Value>, String> {
    match (kind, value) {
        (_, Value::Null) | (Kind::Boolean, Value::Bool(_)) => Ok(None),
        (Kind::Boolean, Value::Number(n)) => match n.as_u64() {
            Some(v @ (0 | 1)) => Ok(Some(Value::Bool(v == 1))),
            _ => Err("expected 0, 1 or a boolean, found another number".into()),
        },
        (Kind::Boolean, other) => Err(format!(
            "expected 0, 1 or a boolean, found {}",
            type_name(other)
        )),
        (Kind::IdString, Value::Number(n)) if n.is_i64() || n.is_u64() => {
            Ok(Some(Value::String(n.to_string())))
        }
        (Kind::IdString, Value::String(text)) if decimal(text) => Ok(None),
        (Kind::IdString, other) => Err(format!(
            "expected an integer or a string of digits, found {}",
            match other {
                Value::Number(_) => "another number",
                Value::String(_) => "another string",
                other => type_name(other),
            }
        )),
        (_, Value::String(text)) => {
            let v10 = timestamp(text, kind == Kind::LocalTime, zone)?;
            Ok((v10 != *text).then_some(Value::String(v10)))
        }
        (_, other) => Err(format!(
            "expected a timestamp string, found {}",
            type_name(other)
        )),
    }
}

/// An integer as `id-string` sends it: an optional `-`, then one or more ASCII digits.
fn decimal(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// `YYYY-MM-DD[T ]HH:MM:SS[.f{1,9}][Z|+hh:mm|-hh:mm]` in the v10 form.
/// A value with no offset is UTC, or in `zone` when `local` is set.
pub fn timestamp<Z: TimeZone>(text: &str, local: bool, zone: &Z) -> Result<String, String> {
    let invalid = || "not an ISO 8601 timestamp".to_owned();
    let (naive, offset) = parse(text).ok_or_else(invalid)?;
    let instant = match offset {
        Some(seconds) => naive - Duration::seconds(seconds),
        None if local => local_to_utc(naive, zone),
        None => naive,
    };
    if !(1..=9999).contains(&instant.year()) {
        return Err("outside the years 1 to 9999".into());
    }
    Ok(ta_clock::canonical(instant.and_utc()))
}

/// Python's zoneinfo reads a local time with `fold=0`: an ambiguous time takes its first
/// occurrence and a time in a gap takes the offset from before the change. Both are the
/// offset in force before the transition.
fn local_to_utc<Z: TimeZone>(naive: NaiveDateTime, zone: &Z) -> NaiveDateTime {
    match zone.from_local_datetime(&naive) {
        LocalResult::Single(at) => at.naive_utc(),
        // Local and chrono-tz can return the two offsets in opposite orders.
        LocalResult::Ambiguous(a, b) => a.naive_utc().min(b.naive_utc()),
        LocalResult::None => {
            // No zone changes its offset twice within two days, so the offset a day
            // and a bit before this wall time is the one in force before the gap.
            let before = zone
                .offset_from_utc_datetime(&(naive - Duration::hours(26)))
                .fix();
            naive - Duration::seconds(i64::from(before.local_minus_utc()))
        }
    }
}

fn digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(bytes.iter().fold(0, |n, b| n * 10 + u32::from(b - b'0')))
}

/// The date, time and offset in seconds east of UTC, or `None` when the text does not
/// have the exact shape `v10_shapes._TIME` accepts or names no real date and time.
fn parse(text: &str) -> Option<(NaiveDateTime, Option<i64>)> {
    let b = text.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = digits(&b[0..4])?;
    let date = NaiveDate::from_ymd_opt(year as i32, digits(&b[5..7])?, digits(&b[8..10])?)
        .filter(|_| year >= 1)?;
    let (hour, minute, second) = (
        digits(&b[11..13])?,
        digits(&b[14..16])?,
        digits(&b[17..19])?,
    );
    let mut rest = &b[19..];
    let mut micro = 0;
    if let Some(after) = rest.strip_prefix(b".") {
        let count = after.iter().take_while(|c| c.is_ascii_digit()).count();
        if !(1..=9).contains(&count) {
            return None;
        }
        // Keep six digits, padding a short fraction and cutting a long one.
        for i in 0..6 {
            micro = micro * 10
                + after
                    .get(i)
                    .filter(|_| i < count)
                    .map_or(0, |d| u32::from(d - b'0'));
        }
        rest = &after[count..];
    }
    let time = NaiveTime::from_hms_micro_opt(hour, minute, second, micro)?;
    let offset = match rest {
        [] => None,
        [b'Z'] => Some(0),
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let hours = i64::from(digits(&[*h1, *h2])?);
            let minutes = i64::from(digits(&[*m1, *m2])?);
            let east = hours * 3600 + minutes * 60;
            Some(if *sign == b'+' { east } else { -east })
        }
        _ => return None,
    };
    Some((NaiveDateTime::new(date, time), offset))
}

/// The canonical form of an aware instant, re-exported for callers that hold a `DateTime`.
pub fn canonical(value: DateTime<Utc>) -> String {
    ta_clock::canonical(value)
}
