//! Five-field APScheduler 3.x semantics, including Monday zero and conjunctive
//! day constraints. Set fields in wall time, but carry exhausted fields in UTC.
use chrono::{
    DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, Offset, TimeZone,
    Timelike, Utc,
};
use chrono_tz::Tz;
use std::{fmt, fs, io, path::Path};
pub use ta_config::cron::CronError;
use ta_config::cron::{Field, Fields};

/// The rules of local time.
#[derive(Debug, Clone)]
pub enum Zone {
    Named(Tz),
    /// The content of the system's zone file.
    File(jiff::tz::TimeZone),
}

impl From<Tz> for Zone {
    fn from(zone: Tz) -> Self {
        Self::Named(zone)
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named(zone) => write!(f, "{zone}")?,
            Self::File(_) => write!(f, "the system's local time")?,
        }
        match self.offset(Utc::now()) {
            Some(offset) => write!(f, ", now UTC{offset}"),
            None => Ok(()),
        }
    }
}

impl Zone {
    /// The zone in `tz`, the value of TZ: a name, or the full path of a zone
    /// file. Without one, the content of `file`, which is /etc/localtime. Its
    /// name proves nothing: a container can mount the file of its host over
    /// the target of a link that still says UTC.
    pub fn local(tz: Option<&str>, file: &Path) -> Result<Self, CronError> {
        let named = |name: &str| {
            let zone = name.parse().map(Self::Named);
            zone.map_err(|_| CronError::TimeZone)
        };
        let path = match tz.filter(|name| !name.is_empty()) {
            Some(name) => match name.trim_start_matches(':') {
                path if path.starts_with('/') => Some(Path::new(path)),
                name => return named(name),
            },
            None => None,
        };
        match fs::read(path.unwrap_or(file)) {
            Ok(rules) => jiff::tz::TimeZone::tzif("", &rules)
                .map(Self::File)
                .map_err(|_| CronError::TimeZone),
            Err(error) if path.is_none() && error.kind() == io::ErrorKind::NotFound => {
                named(&iana_time_zone::get_timezone().map_err(|_| CronError::TimeZone)?)
            }
            Err(_) => Err(CronError::TimeZone),
        }
    }

    fn offset(&self, at: DateTime<Utc>) -> Option<FixedOffset> {
        match self {
            Self::Named(zone) => Some(zone.offset_from_utc_datetime(&at.naive_utc()).fix()),
            Self::File(zone) => {
                let at = jiff::Timestamp::from_second(at.timestamp()).ok()?;
                FixedOffset::east_opt(zone.to_offset(at).seconds())
            }
        }
    }

    /// The instant of a wall time. `fold` takes the second of two, and in a
    /// gap the offset after it. No zone changes twice within two days.
    fn resolve(&self, wall: NaiveDateTime, fold: bool) -> Option<DateTime<Utc>> {
        let day = Duration::days(1);
        let before = self.offset(wall.checked_sub_signed(day)?.and_utc())?;
        let after = self.offset(wall.checked_add_signed(day)?.and_utc())?;
        let at = |offset| Some(wall.checked_sub_offset(offset)?.and_utc());
        let fits = |offset| Some(self.offset(at(offset)?)? == offset);
        at(match (fits(before)?, fits(after)?) {
            (true, false) => before,
            (false, true) => after,
            _ if fold => after,
            _ => before,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Cron {
    zone: Zone,
    minute: Field,
    hour: Field,
    day: Field,
    month: Field,
    weekday: Field,
}

impl Cron {
    pub fn parse(schedule: &str, zone: impl Into<Zone>) -> Result<Self, CronError> {
        let Fields {
            minute,
            hour,
            day,
            month,
            weekday,
        } = Fields::parse(schedule)?;
        Ok(Self {
            zone: zone.into(),
            minute,
            hour,
            day,
            month,
            weekday,
        })
    }
    /// Inclusive. None if no calendar date can satisfy all fields.
    pub fn next_at_or_after(&self, start: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut cursor = start.with_nanosecond(0)?;
        if cursor < start {
            cursor = cursor.checked_add_signed(Duration::seconds(1))?;
        }
        // A full Gregorian cycle covers every weekday/month combination.
        let end_year = (cursor.year() + 400).clamp(2370, 9999);
        while cursor.year() <= end_year {
            let mut wall = cursor
                .with_timezone(&self.zone.offset(cursor)?)
                .naive_local();
            let fold = self.zone.resolve(wall, false)? != cursor;
            // Keep imaginary local times intact while setting lower fields.
            loop {
                match self.advance(wall)? {
                    Advance::Fire => return self.zone.resolve(wall, fold),
                    Advance::Set(target) => wall = target,
                    Advance::Carry(target) => {
                        cursor = self
                            .zone
                            .resolve(wall, fold)?
                            .checked_add_signed(target - wall)?;
                        break;
                    }
                }
            }
        }
        None
    }

    fn advance(&self, wall: NaiveDateTime) -> Option<Advance> {
        use Advance::*;
        let date = wall.date();
        let year = date.year();
        let month = date.month();
        let midnight = |d: NaiveDate| d.and_hms_opt(0, 0, 0);
        if year < 1970 {
            return Some(Set(midnight(NaiveDate::from_ymd_opt(1970, 1, 1)?)?));
        }
        if year > 9999 {
            return None;
        }
        let Some(m) = self.month.next(month) else {
            return Some(Carry(midnight(NaiveDate::from_ymd_opt(year + 1, 1, 1)?)?));
        };
        if m != month {
            return Some(Set(midnight(NaiveDate::from_ymd_opt(year, m, 1)?)?));
        }
        let next_month = date
            .with_day(1)?
            .checked_add_months(chrono::Months::new(1))?;
        let last = next_month.pred_opt()?.day();
        let mut day = self.day.next(date.day()).filter(|&d| d <= last);
        if day.is_none() && self.day.last_day {
            day = Some(last);
        }
        let Some(day) = day else {
            return Some(Carry(midnight(next_month)?));
        };
        if date.day() != day {
            return Some(Set(midnight(date.with_day(day)?)?));
        }
        let weekday = date.weekday().num_days_from_monday();
        let next_day = || Some(Carry(midnight(date.succ_opt()?)?));
        if self.weekday.next(weekday) != Some(weekday) {
            return next_day();
        }
        let Some(hour) = self.hour.next(wall.hour()) else {
            return next_day();
        };
        if hour != wall.hour() {
            return Some(Set(date.and_hms_opt(hour, 0, 0)?));
        }
        let Some(minute) = self.minute.next(wall.minute()) else {
            return Some(Carry(date.and_hms_opt(hour, 0, 0)? + Duration::hours(1)));
        };
        if minute != wall.minute() {
            return Some(Set(date.and_hms_opt(hour, minute, 0)?));
        }
        if wall.second() != 0 {
            return Some(Carry(wall.with_second(0)? + Duration::minutes(1)));
        }
        Some(Fire)
    }

    pub fn after(&self, fire: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.next_at_or_after(fire.checked_add_signed(Duration::microseconds(1))?)
    }

    /// Oldest first, empty when fewer than count fires were found.
    pub fn previous_fire_times(&self, now: DateTime<Utc>, count: usize) -> Vec<DateTime<Utc>> {
        if count == 0 {
            return vec![];
        }
        for window in [
            Duration::hours(1),
            Duration::days(1),
            Duration::days(32),
            Duration::days(3700),
        ] {
            let mut fires = std::collections::VecDeque::new();
            let mut next = self.next_at_or_after(now - window);
            while let Some(fire) = next.filter(|&t| t <= now) {
                if fires.len() == count {
                    fires.pop_front();
                }
                fires.push_back(fire);
                next = self.after(fire);
            }
            if fires.len() == count {
                return fires.into();
            }
        }
        vec![]
    }

    pub fn fires_in_next_day(&self, now: DateTime<Utc>) -> usize {
        let end = now + Duration::days(1);
        std::iter::successors(self.next_at_or_after(now), |&t| self.after(t))
            .take_while(|&t| t < end)
            .take(1600)
            .count()
    }
}

enum Advance {
    Fire,
    Set(NaiveDateTime),
    Carry(NaiveDateTime),
}

pub fn capture_mode_lines(
    schedule: &str,
    listener: bool,
    now: DateTime<Utc>,
    zone: impl Into<Zone>,
) -> Vec<String> {
    if !listener {
        return vec![format!(
            "Capture mode: scheduled only (ENABLE_LISTENER=false); full pass on SCHEDULE ({schedule})"
        )];
    }
    let mut lines = vec![format!(
        "Capture mode: real time; full pass on SCHEDULE ({schedule})"
    )];
    if let Ok(trigger) = Cron::parse(schedule, zone) {
        let fires = trigger.fires_in_next_day(now);
        if fires > 4 {
            lines.push(format!("SCHEDULE runs a full pass {fires} times a day. With the listener on, frequent full passes are deprecated: they find little that is new and spend Telegram's rate limits. A daily pass is enough (default 0 3 * * *)."));
        }
    }
    lines
}
