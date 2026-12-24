//! Recovery export. Both date bounds are inclusive midnights.
use crate::{
    MessageKey, Rows, Value, array, filters::iso, invalid, json::strip_paths, nonempty,
    parse_utc_timestamp, spool, string,
};
use jiff::{
    Timestamp,
    civil::{Date, DateTime},
    tz::Offset,
};
use serde_json::json;
use std::io::{self, Write};

/// Return complete recovery rows (account_id, raw_data, media, versions,
/// reaction_history, snapshots and optional transcripts) in archive order.
/// Apply the query to parent messages within one snapshot. Format database
/// datetimes as "YYYY-MM-DD HH:MM:SS[.ffffff]" and transcript dates as ISO.
pub trait BackupSource {
    /// Test for chat metadata, messages or media in the export snapshot.
    fn has_chat(&mut self, id: i64) -> io::Result<bool>;
    fn messages(&mut self, query: BackupQuery) -> io::Result<Rows<'_>>;
    fn chats(&mut self) -> io::Result<Vec<Value>>;
    fn statistics(&mut self) -> io::Result<Statistics>;
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BackupQuery {
    pub chat_id: Option<i64>,
    pub start: Option<DateTime>,
    pub end: Option<DateTime>,
    pub changed_since: Option<DateTime>,
}
impl BackupQuery {
    pub fn matches(&self, key: MessageKey) -> bool {
        self.chat_id.is_none_or(|id| id == key.chat_id)
            && self.start.is_none_or(|d| key.date >= d)
            && self.end.is_none_or(|d| key.date <= d)
            && key.latest_change >= self.changed_since
    }
}
#[derive(Debug, Default, Clone)]
pub struct BackupFilters {
    pub chat_id: Option<i64>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub changed_since: Option<String>,
}
impl BackupFilters {
    pub fn query(&self) -> io::Result<BackupQuery> {
        let changed_since = self
            .changed_since
            .as_deref()
            .map(|s| {
                parse_utc_timestamp(s).map_err(|_| {
                    invalid(format!(
                        "Invalid --changed-since timestamp: '{s}'. Use ISO 8601."
                    ))
                })
            })
            .transpose()?;
        let midnight = |value: Option<&str>| {
            value
                .filter(|s| !s.is_empty())
                .map(|s| {
                    Date::strptime("%Y-%m-%d", s)
                        .ok()
                        .filter(|d| d.year() > 0)
                        .map(|d| d.at(0, 0, 0, 0))
                        .ok_or_else(|| {
                            invalid(format!("time data '{s}' does not match format '%Y-%m-%d'"))
                        })
                })
                .transpose()
        };
        Ok(BackupQuery {
            chat_id: self.chat_id,
            start: midnight(self.start_date.as_deref())?,
            end: midnight(self.end_date.as_deref())?,
            changed_since,
        })
    }
}

#[derive(Debug, Default, Clone)]
pub struct Statistics {
    pub chats: u64,
    pub messages: u64,
    pub media_files: u64,
    pub total_size_mb: Option<serde_json::Number>,
}
pub fn show_statistics(stats: Statistics, out: &mut impl Write) -> io::Result<()> {
    let line = "=".repeat(60);
    writeln!(out, "\n{line}\nBackup Statistics\n{line}")?;
    writeln!(out, "Chats (per account): {}", stats.chats)?;
    writeln!(out, "Total messages:      {}", stats.messages)?;
    writeln!(out, "Downloaded media:    {}", stats.media_files)?;
    let size = stats.total_size_mb.unwrap_or_else(|| 0.into());
    writeln!(out, "Total storage:       {size} MB")?;
    writeln!(out, "{line}\n")
}
pub fn list_chats(chats: &[Value], out: &mut impl Write) -> io::Result<()> {
    let line = "=".repeat(80);
    writeln!(out, "\n{line}\nBacked Up Chats\n{line}")?;
    writeln!(
        out,
        "{:<8} {:<15} {:<10} {:<40} {:<20}",
        "Account", "ID", "Type", "Name", "Last Updated"
    )?;
    writeln!(out, "{}", "-".repeat(80))?;
    for chat in chats {
        let account = chat["account_id"]
            .as_i64()
            .ok_or_else(|| invalid("Missing account id"))?;
        let id = chat["id"]
            .as_i64()
            .ok_or_else(|| invalid("Missing chat id"))?;
        let kind = string(&chat["type"]);
        let full = format!(
            "{} {}",
            string(&chat["first_name"]),
            string(&chat["last_name"])
        );
        let name = nonempty(&chat["title"]).unwrap_or(full.trim());
        let updated: String = nonempty(&chat["updated_at"])
            .unwrap_or("N/A")
            .chars()
            .take(19)
            .collect();
        writeln!(
            out,
            "{account:<8} {id:<15} {kind:<10} {name:<40} {updated:<20}"
        )?;
    }
    let plural = if chats.len() == 1 { "" } else { "s" };
    writeln!(
        out,
        "{line}\nTotal: {} account-chat pair{plural}\n",
        chats.len()
    )
}

/// Spool once to count the rows before writing the statistics header.
pub fn write_backup(
    source: &mut dyn BackupSource,
    filters: &BackupFilters,
    out: &mut impl Write,
) -> io::Result<usize> {
    let query = filters.query()?;
    let (mut total, mut versions, mut transcripts, mut snapshots) =
        (0usize, 0usize, 0usize, 0usize);
    let rows = crate::checked_rows(source.messages(query)?, None, query.chat_id);
    let rows = spool(rows, true, |row| {
        total += 1;
        versions += array(&row["versions"]).len();
        transcripts += array(&row["transcripts"]).len();
        snapshots += array(&row["snapshots"]).len();
    })?;
    let chats = source.chats()?;
    let now = Offset::UTC.to_datetime(Timestamp::now());
    let header = json!({
        "export_date":format!("{}+00:00",iso(now)),
        "filters": {
            "chat_id": query.chat_id,
            "start_date": filters.start_date,
            "end_date": filters.end_date,
            "changed_since": query.changed_since.map(iso)
        },
        "statistics": {
            "total_messages": total,
            "total_chats": chats.len(),
            "total_message_versions": versions,
            "total_transcripts": transcripts,
            "total_message_snapshots": snapshots
        },
        "chats":chats
    });
    out.write_all(b"{\n")?;
    for (key, value) in header.as_object().unwrap() {
        write!(out, "  \"{key}\": ")?;
        crate::json::pretty(out, value, 2)?;
        out.write_all(b",\n")?;
    }
    out.write_all(b"  \"messages\": [")?;
    for (i, row) in rows.enumerate() {
        let mut row = row?;
        strip_paths(&mut row);
        if i != 0 {
            out.write_all(b",")?;
        }
        out.write_all(b"\n    ")?;
        crate::json::pretty(out, &row, 4)?;
    }
    if total > 0 {
        out.write_all(b"\n  ")?;
    }
    out.write_all(b"]\n}")?;
    Ok(total)
}
