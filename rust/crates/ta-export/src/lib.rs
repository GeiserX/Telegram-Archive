//! Offline exports over a caller-owned archive. Writers are synchronous and never
//! seek the destination. Use a blocking worker when serving an async request.
//!
//! Implement [ChatSource] for a single chat or [backup::BackupSource] for
//! recovery files. The adapter owns snapshot consistency, history assembly and
//! query execution. Supply JSON objects in export key order. Use [ChatQuery::matches]
//! or [backup::BackupQuery::matches] when filtering in memory.
//!
//! A JSON writer reads the next row only after writing the previous one.
//! [html::HtmlExport::write] and [backup::write_backup] require temporary disk
//! space for the selected rows. A recovery file keeps in memory what that space
//! does not take. The ZIP writer retains one page of markup,
//! a message-to-page index, file identities and the ZIP directory.
//!
//! ```
//! use ta_export::{ChatSource, ChatQuery, Rows, write_chat_json, parse_export_window};
//! use serde_json::json;
//! use std::io;
//!
//! struct Sample;
//! impl ChatSource for Sample {
//!     fn messages(&mut self, query: ChatQuery, _: bool) -> io::Result<Rows<'_>> {
//!         assert_eq!((query.account_id, query.chat_id), (1, -2));
//!         Ok(Box::new(std::iter::once(Ok(json!({"id": 1, "text": "Hello"})))))
//!     }
//! }
//! let chat = json!({"account_id": 1, "id": -2, "ref": "sample", "title": "Sample"});
//! let window = parse_export_window(Some("2026-01-01"), None, None)?;
//! let mut bytes = Vec::new();
//! write_chat_json(&mut Sample, &chat, &window, &mut bytes)?;
//! # Ok::<(), io::Error>(())
//! ```
#![forbid(unsafe_code)]

/// Application release printed in HTML exports from both public entry points.
pub const APP_VERSION: &str = env!("TA_APP_VERSION");
/// Names the program in requests to other servers.
pub const USER_AGENT: &str = concat!("Archive-TG/", env!("TA_APP_VERSION"));

pub mod backup;
pub mod cli;
mod filters;
pub mod html;
mod json;
pub mod media;
mod message;
mod text;
mod zip;

pub use filters::*;
pub use json::{export_chat_metadata, write_chat_json};
pub use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
pub use text::{render_text, safe_href};

pub const CHUNK: usize = 1 << 20;
pub type Rows<'a> = Box<dyn Iterator<Item = io::Result<Value>> + 'a>;

/// Return ordered adapter rows from one snapshot, including the complete history
/// and newest-first transcripts of each selected message. Apply the query to the
/// parent message, keyed by account, chat and message id. With render=true also
/// supply raw, reply_to_text, is_pinned, reactions and media file_path/downloaded.
/// Dates in chat rows are ISO strings. Dropping the iterator releases the read.
pub trait ChatSource {
    fn messages(&mut self, query: ChatQuery, render: bool) -> io::Result<Rows<'_>>;
}

// Python str.isalnum accepts Unicode letters and numbers. Rust's
// is_alphanumeric also includes some combining marks.
fn safe_component(name: &str) -> String {
    static OTHER: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[^\pL\pN _-]+").unwrap());
    OTHER.replace_all(name, "").trim().to_owned()
}

pub fn export_names(chat: &Value) -> (&str, String) {
    let title = ["title", "username", "ref"]
        .into_iter()
        .find_map(|k| nonempty(&chat[k]))
        .unwrap_or("Chat");
    (title, safe_component(title))
}

pub fn export_filename(safe_name: &str, format: &str) -> String {
    let ext = if format == "html" { "zip" } else { "json" };
    format!("{safe_name}_export.{ext}")
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}
fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}
fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn flag(value: &Value) -> bool {
    value == true || value.as_i64().is_some_and(|n| n != 0)
}
fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

// Single-chat projections may omit the scope columns. Check any keys still
// present before public JSON drops them or HTML matches transcripts by media id.
fn checked_rows(rows: Rows<'_>, account: Option<i64>, chat: Option<i64>) -> Rows<'_> {
    Box::new(rows.map(move |row| {
        let row = row?;
        let id = row["id"]
            .as_i64()
            .ok_or_else(|| invalid("Missing message id"))?;
        let account = account
            .or_else(|| row["account_id"].as_i64())
            .ok_or_else(|| invalid("Missing account id"))?;
        let chat = chat.or_else(|| row["chat_id"].as_i64());
        let disagrees = |item: &Value, field: &str, expected: Option<i64>| {
            expected.is_some_and(|key| item.get(field).is_some_and(|v| v.as_i64() != Some(key)))
        };
        let wrong_scope = |item: &Value| {
            disagrees(item, "account_id", Some(account)) || disagrees(item, "chat_id", chat)
        };
        if wrong_scope(&row)
            || array(&row["transcripts"])
                .iter()
                .any(|t| wrong_scope(t) || disagrees(t, "message_id", Some(id)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Export rows out of step",
            ));
        }
        Ok(row)
    }))
}

/// Line-delimited JSON keeps the snapshot independent of downstream backpressure.
/// With `in_memory`, rows stay there once the temporary folder takes no more.
fn spool(
    rows: Rows<'_>,
    in_memory: bool,
    mut visit: impl FnMut(&Value),
) -> io::Result<Rows<'static>> {
    let mut file = match tempfile::tempfile() {
        Err(_) if in_memory => None,
        file => Some(file?),
    };
    let (mut saved, mut rest, mut full) = (0, Vec::new(), file.is_none());
    for row in rows {
        let row = row?;
        visit(&row);
        serde_json::to_writer(&mut rest, &row)?;
        rest.push(b'\n');
        if rest.len() >= CHUNK
            && !full
            && let Some(file) = &mut file
        {
            match file.write_all(&rest) {
                Ok(()) => {
                    saved += rest.len() as u64;
                    rest.clear();
                }
                Err(_) if in_memory => full = true,
                Err(e) => return Err(e),
            }
        }
    }
    let file: Box<dyn Read> = match file {
        Some(mut file) => {
            file.rewind()?;
            Box::new(file.take(saved))
        }
        None => Box::new(io::empty()),
    };
    Ok(Box::new(
        BufReader::with_capacity(CHUNK, file.chain(io::Cursor::new(rest)))
            .lines()
            .map(|line| Ok(serde_json::from_str(&line?)?)),
    ))
}

#[cfg(test)]
mod export_compatibility {
    use super::*;
    #[test]
    fn filename_and_folder_use_letters_and_numbers() {
        let name = " नमसते-Ⅶ_2 ";
        let chat = serde_json::json!({"title":name});
        assert_eq!(export_names(&chat).1, "नमसत-Ⅶ_2");
        assert_eq!(html::safe_top_name(name), "नमसत-Ⅶ_2");
    }
    #[test]
    fn sql_bounds_cover_legacy_fractional_precision() {
        for (short, long) in [
            ("00", "00.000000"),
            ("00.5", "00.500000"),
            ("00.12345", "00.123450"),
        ] {
            let dt = format!("2025-02-01T10:00:{long}").parse().unwrap();
            assert_eq!(
                timestamp_bound(dt, false),
                format!("2025-02-01 10:00:{short}")
            );
            assert_eq!(
                timestamp_bound(dt, true),
                format!("2025-02-01 10:00:{long}")
            );
        }
    }
}
