use crate::{
    Chat, Error, Result,
    db::Args,
    page::{self, Filters, Window},
};
use axum::{
    Json,
    http::header::CACHE_CONTROL,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Offset, TimeZone};
use chrono_tz::Tz;
use serde_json::{Value, json};

const BAD_DATE: &str = "Invalid date format. Use YYYY-MM-DD";
const BAD_MONTH: &str = "Invalid month format. Use YYYY-MM";

pub fn cursor(raw: &str) -> Result<NaiveDateTime> {
    let invalid = || Error::bad("Invalid before_date format. Use ISO 8601.");
    let iso = raw.replace('Z', "+00:00");
    let result = DateTime::parse_from_rfc3339(&iso)
        .map(|t| t.naive_utc())
        .ok()
        .or_else(|| {
            let normalized = iso.replace(' ', "T");
            for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y%m%dT%H%M%S%.f"] {
                if let Ok(dt) = DateTime::parse_from_str(&normalized, &format!("{format}%#z")) {
                    return Some(dt.naive_utc());
                }
                if let Ok(dt) = NaiveDateTime::parse_from_str(&normalized, format) {
                    return Some(dt);
                }
            }
            ["%Y-%m-%d", "%Y%m%d"].iter().find_map(|f| {
                NaiveDate::parse_from_str(&normalized, f)
                    .ok()?
                    .and_hms_opt(0, 0, 0)
            })
        })
        .filter(|d| (1..=9999).contains(&d.year()))
        .ok_or_else(invalid)?;
    Ok(result - Duration::nanoseconds(i64::from(result.and_utc().timestamp_subsec_nanos() % 1000)))
}

fn timezone(name: &str) -> Result<Tz> {
    if name.len() > 255 {
        return Err(Error::bad("Invalid timezone"));
    }
    if name.eq_ignore_ascii_case("utc") {
        return Ok(Tz::UTC);
    }
    name.parse().map_err(|_| Error::bad("Invalid timezone"))
}

// ZoneInfo's fold=0 picks the first instant during a repeated midnight
// and the pre-transition offset during a gap (including a skipped day).
fn midnight(day: NaiveDate, zone: Tz) -> Result<NaiveDateTime> {
    let local = day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| Error::bad(BAD_DATE))?;
    for hour in 0..=48 {
        if let Some(dt) = zone
            .from_local_datetime(&(local - Duration::hours(hour)))
            .earliest()
        {
            return Ok(local - dt.offset().fix());
        }
    }
    Err(Error::bad("Invalid timezone"))
}

pub async fn by_date(mut chat: Chat) -> Result<Json<Value>> {
    let p = &mut chat.params;
    let raw = p.required("date");
    let tz = p.string("timezone");
    let topic = p.int("topic_id");
    p.finish()?;
    let zone = tz
        .as_deref()
        .map(timezone)
        .transpose()?
        .unwrap_or(chat.viewer.timezone);
    let date = NaiveDate::parse_from_str(&raw, "%Y-%m-%d")
        .ok()
        .filter(|d| (2..=9998).contains(&d.year()) && raw.as_bytes().get(4) == Some(&b'-'))
        .ok_or_else(|| Error::bad(BAD_DATE))?;
    let target = midnight(date, zone)?;
    let filters = Filters::topic(topic);
    for forward in [true, false] {
        if let Some(row) = page::read(&chat, &filters, Window::Date(target, forward))
            .await?
            .pop()
        {
            return Ok(Json(row));
        }
    }
    Err(Error::missing("No messages found for this date"))
}

pub async fn dates(mut chat: Chat) -> Result<Response> {
    let p = &mut chat.params;
    let month = p.required("month");
    let name = p.required("timezone");
    let topic = p.int("topic_id");
    p.finish()?;
    let first = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d")
        .ok()
        .filter(|d| (2..=9998).contains(&d.year()) && d.format("%Y-%m").to_string() == month)
        .ok_or_else(|| Error::bad(BAD_MONTH))?;
    let zone = timezone(&name)?;
    let mut args = Args::scoped(&chat);
    let topic_sql = topic
        .map(|n| format!(" AND COALESCE(m.reply_to_top_id,1)={}", args.id(n)))
        .unwrap_or_default();
    let mut ranges = vec![];
    let mut start = args.date(midnight(first, zone)?);
    for day in first.iter_days().take_while(|d| d.month() == first.month()) {
        let end = args.date(midnight(day + Duration::days(1), zone)?);
        let label = args.text(day.to_string());
        ranges.push(format!("({label},{start},{end})"));
        start = end;
    }
    let sql = format!(
        "WITH days(day,lo,hi) AS (VALUES {}) SELECT day FROM days
        WHERE EXISTS (SELECT 1 FROM messages m WHERE m.account_id=$1 AND m.chat_id=$2
            AND m.date>=days.lo AND m.date<days.hi{topic_sql}) ORDER BY day",
        ranges.join(",")
    );
    let dates = args
        .rows(chat.db(), sql)
        .await?
        .into_iter()
        .map(|mut row| row["day"].take())
        .collect::<Vec<_>>();
    Ok((
        [(CACHE_CONTROL, "private, no-store")],
        Json(json!({
            "month":month,"timezone":zone.name(),"topic_id":topic,"dates":dates
        })),
    )
        .into_response())
}
