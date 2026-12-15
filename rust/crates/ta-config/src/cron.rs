//! The five-field schedule syntax of APScheduler 3.x, shared by the scheduler
//! and configuration checks so both accept exactly the same expressions.
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CronError {
    #[error("Wrong number of fields; got {0}, expected 5")]
    FieldCount(usize),
    #[error("Invalid cron expression for field {0}")]
    Invalid(&'static str),
    #[error("Unknown time zone")]
    TimeZone,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

#[derive(Debug, Clone, Copy, Default)]
pub struct Field {
    bits: u64,
    pub last_day: bool,
}

impl Field {
    pub fn parse(
        raw: &str,
        field: &'static str,
        min: u32,
        max: u32,
        names: &[&str],
    ) -> Result<Self, CronError> {
        let mut out = Self::default();
        let error = || CronError::Invalid(field);
        let number = |s: &str| {
            if s.is_empty() {
                return Err(error());
            }
            s.chars().try_fold(0u32, |acc, c| {
                let digit = decimal(c).ok_or_else(error)?;
                acc.checked_mul(10)
                    .and_then(|n| n.checked_add(digit))
                    .ok_or_else(error)
            })
        };
        for item in raw.split(',') {
            let lower = item.to_ascii_lowercase();
            if field == "day" && lower.starts_with("last") {
                out.last_day = true;
                continue;
            }
            let (first, last, step) =
                if !names.is_empty() && lower.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    // The 3.x name matchers consume only the name or name range.
                    // In particular mon-fri/2 matches every weekday.
                    let named = |s: &str| {
                        let end = s
                            .find(|c: char| !c.is_ascii_alphabetic())
                            .unwrap_or(s.len());
                        names
                            .iter()
                            .position(|n| *n == &s[..end])
                            .map(|i| (i as u32 + min, end))
                            .ok_or_else(error)
                    };
                    let (first, end) = named(&lower)?;
                    let rest = &lower[end..];
                    let last = match rest.strip_prefix('-') {
                        Some(s) if s.starts_with(|c: char| c.is_ascii_alphabetic()) => named(s)?.0,
                        _ => first,
                    };
                    (first, last, None)
                } else {
                    let (base, step) = match item.split_once('/') {
                        Some((base, s)) => (base, Some(number(s)?)),
                        None => (item, None),
                    };
                    let (first, last) = if base == "*" {
                        (min, max)
                    } else if let Some((a, b)) = base.split_once('-') {
                        (number(a)?, number(b)?)
                    } else {
                        let n = number(base)?;
                        (n, if step.is_some() { max } else { n })
                    };
                    (first, last, step)
                };
            if first < min
                || last > max
                || first > last
                || step.is_some_and(|n| n == 0 || n > (if last == 0 { max } else { last }) - first)
            {
                return Err(error());
            }
            for n in (first..=last).step_by(step.unwrap_or(1) as usize) {
                out.bits |= 1 << n;
            }
        }
        Ok(out)
    }

    pub fn next(self, from: u32) -> Option<u32> {
        let bits = self.bits.checked_shr(from)?;
        (bits != 0).then(|| from + bits.trailing_zeros())
    }
}

/// The five fields of a schedule, without a time zone.
#[derive(Debug, Clone, Copy)]
pub struct Fields {
    pub minute: Field,
    pub hour: Field,
    pub day: Field,
    pub month: Field,
    pub weekday: Field,
}

impl Fields {
    pub fn parse(schedule: &str) -> Result<Self, CronError> {
        let parts: Vec<_> = schedule.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = parts.as_slice() else {
            return Err(CronError::FieldCount(parts.len()));
        };
        Ok(Self {
            month: Field::parse(month, "month", 1, 12, &MONTHS)?,
            day: Field::parse(day, "day", 1, 31, &[])?,
            weekday: Field::parse(weekday, "day_of_week", 0, 6, &DAYS)?,
            hour: Field::parse(hour, "hour", 0, 23, &[])?,
            minute: Field::parse(minute, "minute", 0, 59, &[])?,
        })
    }
}

// Unicode Nd digits form consecutive sequences of 0 through 9. Some
// adjacent alphabets have no separator, hence the modulo operation.
fn decimal(c: char) -> Option<u32> {
    if c.is_ascii() {
        return c.to_digit(10);
    }
    static DIGIT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^\p{Nd}$").unwrap());
    let is_digit = |ch: char| DIGIT.is_match(ch.encode_utf8(&mut [0; 4]));
    if !is_digit(c) {
        return None;
    }
    let mut start = c as u32;
    while start > 0 && char::from_u32(start - 1).is_some_and(is_digit) {
        start -= 1;
    }
    Some((c as u32 - start) % 10)
}

#[cfg(test)]
mod tests {
    use super::Field;

    #[test]
    fn next_past_the_last_bit_is_none() {
        let minute = Field::parse("*", "minute", 0, 59, &[]).unwrap();
        assert_eq!(minute.next(59), Some(59));
        assert_eq!(minute.next(63), None);
        assert_eq!(minute.next(64), None);
        assert_eq!(minute.next(u32::MAX), None);
        let one = Field::parse("5", "minute", 0, 59, &[]).unwrap();
        assert_eq!(one.next(0), Some(5));
        assert_eq!(one.next(6), None);
    }
}
