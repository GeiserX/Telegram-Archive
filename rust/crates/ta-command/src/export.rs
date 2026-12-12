use crate::{Export, ExportChat, Failure, Format};
use std::collections::BTreeSet;
use time::{Date, Month, PrimitiveDateTime, format_description::well_known::Iso8601};

/// Naive UTC. Archive export includes the end instant. Single-chat export
/// excludes it, after advancing a bare end date to the following midnight;
/// a bare `--to 9999-12-31` gives no end.
#[derive(Debug, PartialEq, Eq)]
pub struct Window {
    pub start: Option<PrimitiveDateTime>,
    pub end: Option<PrimitiveDateTime>,
    pub changed_since: Option<PrimitiveDateTime>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Html {
    pub media: BTreeSet<String>,
    pub max_file_bytes: u64,
    pub players: bool,
}

fn timestamp(input: &str) -> Option<PrimitiveDateTime> {
    let utc = ta_messages::parse_utc_timestamp(input)?;
    PrimitiveDateTime::parse(&utc, &Iso8601::DEFAULT).ok()
}

fn day(input: &str) -> Option<PrimitiveDateTime> {
    let mut parts = input.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || year.len() != 4
        || month.len() > 2
        || day.len() > 2
        || ![year, month, day]
            .iter()
            .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let year = year.parse().ok()?;
    if year == 0 {
        return None;
    }
    Date::from_calendar_date(
        year,
        Month::try_from(month.parse::<u8>().ok()?).ok()?,
        day.parse().ok()?,
    )
    .ok()
    .map(Date::midnight)
}

impl Export {
    pub fn window(&self) -> Result<Window, Failure> {
        let bound = |value: Option<&str>| {
            value
                .filter(|s| !s.is_empty())
                .map(|v| {
                    day(v).ok_or_else(|| {
                        Failure::failed("Export failed: Invalid date. Use YYYY-MM-DD.")
                    })
                })
                .transpose()
        };
        let changed_since = self
            .changed_since
            .as_deref()
            .map(|s| {
                timestamp(s).ok_or_else(|| {
                    Failure::failed(
                        "Export failed: Invalid --changed-since timestamp. Use ISO 8601.",
                    )
                })
            })
            .transpose()?;
        Ok(Window {
            start: bound(self.start_date.as_deref())?,
            end: bound(self.end_date.as_deref())?,
            changed_since,
        })
    }
}

fn refused(reason: &str) -> Failure {
    Failure::Refused(format!("Export refused: {reason}"))
}

// A bare upper date (any ISO 8601 date-only form, such as 2024-01-05 or
// 20240105) includes its whole day: the cutoff is the next midnight. A bare
// 9999-12-31 has no next midnight, so it has no upper cutoff at all.
// Explicit timestamps, including midnight, stay exclusive.
fn bound(value: &str, upper: bool) -> Result<Option<PrimitiveDateTime>, Failure> {
    let parsed = timestamp(value)
        .filter(|_| value == value.trim())
        .ok_or_else(|| {
            refused(if upper {
                "Invalid to date. Use ISO 8601."
            } else {
                "Invalid from date. Use ISO 8601."
            })
        })?;
    if upper && !value.contains(['T', 't', ' ']) && Date::parse(value, &Iso8601::DEFAULT).is_ok() {
        return Ok(parsed
            .date()
            .next_day()
            .filter(|day| day.year() <= 9999)
            .map(Date::midnight));
    }
    Ok(Some(parsed))
}

impl ExportChat {
    pub fn window(&self) -> Result<Window, Failure> {
        let start = self
            .from_date
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| bound(s, false))
            .transpose()?
            .flatten();
        let end = self
            .to_date
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| bound(s, true))
            .transpose()?
            .flatten();
        if start.zip(end).is_some_and(|(a, b)| a >= b) {
            return Err(refused("'from' must be before 'to'"));
        }
        let changed_since = self
            .changed_since
            .as_deref()
            .map(|s| {
                timestamp(s)
                    .ok_or_else(|| refused("Invalid changed_since timestamp. Use ISO 8601."))
            })
            .transpose()?;
        Ok(Window {
            start,
            end,
            changed_since,
        })
    }

    pub fn html(&self) -> Result<Option<Html>, Failure> {
        const KINDS: [&str; 7] = [
            "photo",
            "video",
            "voice",
            "video_note",
            "gif",
            "sticker",
            "file",
        ];
        if self.format == Format::Json {
            if self.media.is_some() || self.max_file_mb.is_some() || self.no_players {
                return Err(refused(
                    "media, max_file_mb and players apply to format=html only",
                ));
            }
            return Ok(None);
        }
        let mut media = BTreeSet::new();
        for item in self
            .media
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !KINDS.contains(&item) {
                return Err(refused(&format!(
                    "Unknown media type '{item}'. Use any of: {}",
                    KINDS.join(", ")
                )));
            }
            media.insert(item.to_string());
        }
        let text = self.max_file_mb.as_deref().unwrap_or("50");
        let mb = text
            .parse::<u64>()
            .ok()
            .filter(|v| {
                (1..=3900).contains(v)
                    && text.len() <= 4
                    && text.bytes().all(|b| b.is_ascii_digit())
            })
            .ok_or_else(|| refused("max_file_mb must be a whole number from 1 to 3900"))?;
        Ok(Some(Html {
            media,
            max_file_bytes: mb * 1024 * 1024,
            players: !self.no_players,
        }))
    }
}
