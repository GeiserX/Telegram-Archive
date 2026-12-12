use crate::{Value, invalid};
use jiff::{
    ToSpan,
    civil::{Date, DateTime},
    tz::TimeZone,
};
use regex::Regex;
use serde_json::json;
use std::{collections::BTreeSet, io, sync::LazyLock};

/// SQL bounds for export windows. SQLite compares stored timestamps as text.
/// Use the shortest spelling for >= and <, so .5 and .500000 both match
/// the lower bound and both fall outside an exclusive upper bound. An
/// inclusive upper bound must sort after every spelling of the same instant.
pub fn timestamp_bound(dt: DateTime, inclusive_end: bool) -> String {
    let mut stamp = format!("{dt:.6}").replace('T', " ");
    if !inclusive_end {
        stamp.truncate(stamp.trim_end_matches('0').trim_end_matches('.').len());
    }
    stamp
}

pub const MEDIA_KINDS: [&str; 7] = [
    "photo",
    "video",
    "voice",
    "video_note",
    "gif",
    "sticker",
    "file",
];
pub const DEFAULT_MAX_FILE_MB: u64 = 50;
pub const MAX_FILE_MB_LIMIT: u64 = 3900;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlExportOptions {
    pub media: BTreeSet<&'static str>,
    pub max_file_bytes: u64,
    pub players: bool,
}

impl Default for HtmlExportOptions {
    fn default() -> Self {
        Self {
            media: BTreeSet::new(),
            max_file_bytes: DEFAULT_MAX_FILE_MB << 20,
            players: true,
        }
    }
}
pub fn parse_media_kinds(value: Option<&str>) -> io::Result<BTreeSet<&'static str>> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|name| {
            MEDIA_KINDS.into_iter().find(|k| *k == name).ok_or_else(|| {
                invalid(format!(
                    "Unknown media type '{name}'. Use any of: {}",
                    MEDIA_KINDS.join(", ")
                ))
            })
        })
        .collect()
}
pub fn parse_export_options(
    format: &str,
    media: Option<&str>,
    max_file_mb: Option<&str>,
    players: Option<&str>,
) -> io::Result<Option<HtmlExportOptions>> {
    match format {
        "json" if media.or(max_file_mb).or(players).is_some() => {
            return Err(invalid(
                "media, max_file_mb and players apply to format=html only",
            ));
        }
        "json" => return Ok(None),
        "html" => (),
        _ => return Err(invalid("Invalid format. Use json or html.")),
    }
    let media = parse_media_kinds(media)?;
    let mb = match max_file_mb {
        None => DEFAULT_MAX_FILE_MB,
        Some(s) => s
            .parse::<u64>()
            .ok()
            .filter(|n| {
                s.len() <= 4
                    && s.bytes().all(|b| b.is_ascii_digit())
                    && (1..=MAX_FILE_MB_LIMIT).contains(n)
            })
            .ok_or_else(|| {
                invalid(format!(
                    "max_file_mb must be a whole number from 1 to {MAX_FILE_MB_LIMIT}"
                ))
            })?,
    };
    let players = match players.unwrap_or("true").to_ascii_lowercase().as_str() {
        "true" => true,
        "false" => false,
        _ => return Err(invalid("players must be true or false")),
    };
    Ok(Some(HtmlExportOptions {
        media,
        max_file_bytes: mb << 20,
        players,
    }))
}

pub fn export_timezone(name: Option<&str>) -> TimeZone {
    name.and_then(|n| TimeZone::get(n).ok())
        .unwrap_or(TimeZone::UTC)
}

// Parse to civil UTC so the final microsecond of year 9999 is representable.
fn parse_iso(s: &str) -> Option<DateTime> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^([0-9]{4})-?([0-9]{2})-?([0-9]{2})(?:[Tt ]([0-9]{2})(?::?([0-9]{2})(?::?([0-9]{2}))?)?(?:[.,]([0-9]+))?(?:Z|([+-])([0-9]{2})(?::?([0-9]{2}))?(?::?([0-9]{2}))?)?)?$").unwrap()
    });
    let p = ISO.captures(s)?;
    // Basic and extended ISO forms may differ between date, time and
    // offset. Separators within any one of those components must agree.
    for first in [1, 4, 9] {
        if let (Some(a), Some(b), Some(c)) = (p.get(first), p.get(first + 1), p.get(first + 2))
            && b.start() - a.end() != c.start() - b.end()
        {
            return None;
        }
    }
    let part = |n: usize| p.get(n).map_or(0, |m| m.as_str().parse::<i8>().unwrap());
    let fraction = p.get(7).map_or("", |m| m.as_str());
    let micros = format!("{:0<6}", &fraction[..fraction.len().min(6)])
        .parse::<i32>()
        .ok()?;
    let dt = DateTime::new(
        p[1].parse().ok()?,
        part(2),
        part(3),
        part(4),
        part(5),
        part(6),
        micros * 1000,
    )
    .ok()?;
    if dt.year() < 1 || part(9) > 23 || part(10) > 59 || part(11) > 59 {
        return None;
    }
    let sign = if p.get(8).is_some_and(|m| m.as_str() == "-") {
        -1
    } else {
        1
    };
    let offset = i32::from(part(9)) * 3600 + i32::from(part(10)) * 60 + i32::from(part(11));
    let utc = dt.checked_sub((sign * offset).seconds()).ok()?;
    (utc.year() >= 1).then_some(utc)
}

pub fn parse_utc_timestamp(s: &str) -> io::Result<DateTime> {
    parse_iso(s.trim()).ok_or_else(|| invalid("Invalid changed_since timestamp. Use ISO 8601."))
}
pub(crate) fn iso(dt: DateTime) -> String {
    if dt.subsec_nanosecond() == 0 {
        format!("{dt:.0}")
    } else {
        format!("{dt:.6}")
    }
}
pub fn parse_export_bound(value: &str, param: &str, exclusive_end: bool) -> io::Result<DateTime> {
    let dt =
        parse_iso(value).ok_or_else(|| invalid(format!("Invalid {param} date. Use ISO 8601.")))?;
    if exclusive_end && matches!(value.len(), 8 | 10) {
        Ok(dt
            .checked_add(1.day())
            .unwrap_or_else(|_| Date::MAX.at(23, 59, 59, 999_999_000)))
    } else {
        Ok(dt)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportWindow {
    pub from_date: Option<String>,
    pub to_date: Option<String>,
    pub parsed_from: Option<DateTime>,
    pub parsed_to: Option<DateTime>,
    pub changed_since: Option<DateTime>,
}
pub fn parse_export_window(
    from: Option<&str>,
    to: Option<&str>,
    changed: Option<&str>,
) -> io::Result<ExportWindow> {
    let parsed_from = from
        .filter(|s| !s.is_empty())
        .map(|s| parse_export_bound(s, "from", false))
        .transpose()?;
    let parsed_to = to
        .filter(|s| !s.is_empty())
        // Archive timestamps have microsecond precision and there is no
        // representable next midnight for the last calendar day.
        .filter(|s| !matches!(*s, "9999-12-31" | "99991231"))
        .map(|s| parse_export_bound(s, "to", true))
        .transpose()?;
    if parsed_from.zip(parsed_to).is_some_and(|(a, b)| a >= b) {
        return Err(invalid("'from' must be before 'to'"));
    }
    Ok(ExportWindow {
        from_date: from.map(str::to_owned),
        to_date: to.map(str::to_owned),
        parsed_from,
        parsed_to,
        changed_since: changed.map(parse_utc_timestamp).transpose()?,
    })
}

impl ExportWindow {
    pub fn filters(&self) -> Option<Value> {
        if self.parsed_from.is_none()
            && self.parsed_to.is_none()
            && self.changed_since.is_none()
            && !matches!(self.to_date.as_deref(), Some("9999-12-31" | "99991231"))
        {
            return None;
        }
        let mut f = json!({"from":self.from_date,"to":self.to_date});
        if let Some(dt) = self.changed_since {
            f["changed_since"] = iso(dt).into();
        }
        Some(f)
    }
    pub fn query(&self, chat: &Value) -> io::Result<ChatQuery> {
        Ok(ChatQuery {
            account_id: chat["account_id"]
                .as_i64()
                .ok_or_else(|| invalid("Missing account id"))?,
            chat_id: chat["id"]
                .as_i64()
                .ok_or_else(|| invalid("Missing chat id"))?,
            from: self.parsed_from,
            to: self.parsed_to,
            changed_since: self.changed_since,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatQuery {
    pub account_id: i64,
    pub chat_id: i64,
    pub from: Option<DateTime>,
    pub to: Option<DateTime>,
    pub changed_since: Option<DateTime>,
}

/// The latest change is the maximum of creation, deletion, captured text
/// and media versions, observed snapshots and observed reaction history.
/// Compute it for this account and message only, independently of send date.
#[derive(Clone, Copy, Debug)]
pub struct MessageKey {
    pub account_id: i64,
    pub chat_id: i64,
    pub date: DateTime,
    pub latest_change: Option<DateTime>,
}
impl ChatQuery {
    pub fn matches(&self, key: MessageKey) -> bool {
        key.account_id == self.account_id
            && key.chat_id == self.chat_id
            && self.from.is_none_or(|d| key.date >= d)
            && self.to.is_none_or(|d| key.date < d)
            && key.latest_change >= self.changed_since
    }
}
