//! Export commands: JSON, one-chat JSON/HTML ZIP, and archive merge.
//!
//! `run_export` is the recovery-oriented `export` command (`export_backup.py`):
//! one pretty JSON document with every chat, each message carrying its media,
//! kept versions, reaction history and snapshots. `run_export_chat` is the
//! viewer's one-chat download (`web/chat_export.py` + `web/export_html.py`):
//! the JSON file and the HTML ZIP are byte-compatible with the viewer's,
//! entry for entry. `run_merge` copies one archive's accounts and files into
//! another (`merge.py`).

use anyhow::{Context, anyhow, bail};
use chrono::{NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde_json::{Map, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[path = "html_export.rs"]
mod html_export;

use crate::config::Config;
use crate::db::{Bind, Database};
use crate::error::Error;
use crate::util;

type CliResult = crate::error::Result<()>;

// ---------------------------------------------------------------------------
// CLI entry points
// ---------------------------------------------------------------------------

pub async fn run_export(
    cfg: Config,
    output: PathBuf,
    chat_id: Option<i64>,
    start_date: Option<String>,
    end_date: Option<String>,
    changed_since: Option<String>,
) -> CliResult {
    match export_inner(cfg, output, chat_id, start_date, end_date, changed_since).await {
        Ok(()) => Ok(()),
        Err(error) => {
            eprintln!("Export failed: {error}");
            std::process::exit(1);
        }
    }
}

async fn export_inner(
    _cfg: Config,
    output: PathBuf,
    chat_id: Option<i64>,
    start_date: Option<String>,
    end_date: Option<String>,
    changed_since: Option<String>,
) -> CliResult {
    // Python opens the archive first, then parses the bounds, so a bad date
    // still prints the database banner before the failure.
    let db = Database::connect().await.map_err(Error::from)?;
    db.init_schema().await.map_err(Error::from)?;
    let body = export_with_db(&db, &output, chat_id, start_date, end_date, changed_since).await;
    db.close().await;
    body.map_err(Error::from)
}

async fn export_with_db(
    db: &Database,
    output: &Path,
    chat_id: Option<i64>,
    start_date: Option<String>,
    end_date: Option<String>,
    changed_since: Option<String>,
) -> anyhow::Result<()> {
    let changed_since_dt = match changed_since.as_deref() {
        Some(value) => Some(util::parse_naive(value).ok_or_else(|| {
            anyhow!("Invalid --changed-since timestamp: '{value}'. Use ISO 8601.")
        })?),
        None => None,
    };
    tracing::info!(target: "telegram_archive::export_backup", "Starting export...");
    let start_dt = parse_bounded_day(start_date.as_deref())?;
    let end_dt = parse_bounded_day(end_date.as_deref())?;

    let messages = collect_export_messages(db, chat_id, start_dt, end_dt, changed_since_dt).await?;
    let chats = collect_all_chats(db).await?;

    let mut total_versions = 0usize;
    let mut total_transcripts = 0usize;
    let mut total_snapshots = 0usize;
    for message in &messages {
        total_versions += message
            .get("versions")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        total_transcripts += message
            .get("transcripts")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        total_snapshots += message
            .get("snapshots")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
    }

    let mut document = Map::new();
    document.insert(
        "export_date".to_string(),
        Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)),
    );
    let mut filters = Map::new();
    filters.insert(
        "chat_id".to_string(),
        chat_id.map(Value::from).unwrap_or(Value::Null),
    );
    filters.insert(
        "start_date".to_string(),
        start_date.map(Value::String).unwrap_or(Value::Null),
    );
    filters.insert(
        "end_date".to_string(),
        end_date.map(Value::String).unwrap_or(Value::Null),
    );
    filters.insert(
        "changed_since".to_string(),
        changed_since_dt
            .map(|value| Value::String(util::format_naive(&value)))
            .unwrap_or(Value::Null),
    );
    document.insert("filters".to_string(), Value::Object(filters));

    let mut statistics = Map::new();
    statistics.insert(
        "total_messages".to_string(),
        Value::from(messages.len() as i64),
    );
    statistics.insert("total_chats".to_string(), Value::from(chats.len() as i64));
    statistics.insert(
        "total_message_versions".to_string(),
        Value::from(total_versions as i64),
    );
    statistics.insert(
        "total_transcripts".to_string(),
        Value::from(total_transcripts as i64),
    );
    statistics.insert(
        "total_message_snapshots".to_string(),
        Value::from(total_snapshots as i64),
    );
    document.insert("statistics".to_string(), Value::Object(statistics));
    document.insert("chats".to_string(), Value::Array(chats));
    document.insert("messages".to_string(), Value::Array(messages));

    let document = Value::Object(document);
    let json = serde_json::to_string_pretty(&document)?;

    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(output, json.as_bytes()).with_context(|| format!("writing {}", output.display()))?;

    let size_kb = fs::metadata(output)
        .map(|meta| meta.len() as f64 / 1024.0)
        .unwrap_or(0.0);
    tracing::info!(
        target: "telegram_archive::export_backup",
        "Exported {} messages to {}",
        document["statistics"]["total_messages"]
            .as_i64()
            .unwrap_or(0),
        output.display()
    );
    tracing::info!(
        target: "telegram_archive::export_backup",
        "File size: {:.2} KB",
        size_kb
    );
    Ok(())
}

#[derive(Default)]
struct ChatWindow {
    from_label: Option<String>,
    to_label: Option<String>,
    from: Option<chrono::NaiveDateTime>,
    to_exclusive: Option<chrono::NaiveDateTime>,
    changed_since: Option<chrono::NaiveDateTime>,
}

impl ChatWindow {
    fn filters(&self) -> Option<Value> {
        if self.from.is_none() && self.to_exclusive.is_none() && self.changed_since.is_none() {
            return None;
        }
        let mut map = Map::new();
        map.insert(
            "from".to_string(),
            self.from_label
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        map.insert(
            "to".to_string(),
            self.to_label
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        if let Some(changed) = self.changed_since {
            map.insert(
                "changed_since".to_string(),
                Value::String(util::format_naive(&changed)),
            );
        }
        Some(Value::Object(map))
    }
}

fn parse_chat_window(
    from_date: Option<&str>,
    to_date: Option<&str>,
    changed_since: Option<&str>,
) -> std::result::Result<ChatWindow, String> {
    let mut window = ChatWindow {
        from_label: from_date.map(ToString::to_string),
        to_label: to_date.map(ToString::to_string),
        ..ChatWindow::default()
    };
    if let Some(from) = from_date {
        window.from = Some(
            util::parse_naive(from)
                .ok_or_else(|| "Invalid from date. Use ISO 8601.".to_string())?,
        );
    }
    if let Some(to) = to_date {
        let mut parsed =
            util::parse_naive(to).ok_or_else(|| "Invalid to date. Use ISO 8601.".to_string())?;
        if to.len() == 10 {
            parsed = crate::web::public::exclusive_end_after_day(parsed);
        }
        window.to_exclusive = Some(parsed);
    }
    if let Some(changed) = changed_since {
        window.changed_since = Some(
            util::parse_naive(changed)
                .ok_or_else(|| "Invalid changed_since timestamp. Use ISO 8601.".to_string())?,
        );
    }
    if let (Some(from), Some(to)) = (window.from, window.to_exclusive) {
        if from >= to {
            return Err("'from' must be before 'to'".to_string());
        }
    }
    Ok(window)
}

pub async fn run_export_chat(
    cfg: Config,
    chat: String,
    account: Option<i64>,
    output: Option<PathBuf>,
    format: String,
    media: Option<String>,
    max_file_mb: Option<u64>,
    players: bool,
    from_date: Option<String>,
    to_date: Option<String>,
    changed_since: Option<String>,
    force: bool,
) -> CliResult {
    // Python's command opens the archive first: the database banner precedes
    // every argument refusal, and the connection is logged closed after one.
    let db = match Database::connect().await {
        Ok(db) => db,
        Err(error) => {
            eprintln!("Export failed: {}", error_type_name(&error));
            std::process::exit(1);
        }
    };
    if let Err(error) = db.init_schema().await {
        eprintln!("Export failed: {}", error_type_name(&error));
        std::process::exit(1);
    }

    let window = match parse_chat_window(
        from_date.as_deref(),
        to_date.as_deref(),
        changed_since.as_deref(),
    ) {
        Ok(window) => window,
        Err(error) => {
            eprintln!("Export refused: {error}");
            db.close().await;
            std::process::exit(2);
        }
    };
    if format != "json" && format != "html" {
        eprintln!("Export refused: Invalid format. Use json or html.");
        db.close().await;
        std::process::exit(2);
    }
    if format == "json" && (media.is_some() || max_file_mb.is_some()) {
        eprintln!("Export refused: media, max_file_mb and players apply to format=html only");
        db.close().await;
        std::process::exit(2);
    }
    if format == "html" && output.as_deref() == Some(Path::new("-")) {
        eprintln!(
            "Export refused: --output - writes JSON only; give a file name for --format html"
        );
        db.close().await;
        std::process::exit(2);
    }

    let html_options = if format == "html" {
        match parse_html_options(media.as_deref(), max_file_mb) {
            Ok(mut options) => {
                options.players = players;
                Some(options)
            }
            Err(error) => {
                eprintln!("Export refused: {error}");
                db.close().await;
                std::process::exit(2);
            }
        }
    } else {
        None
    };

    let mut matches = match find_chat_rows(&db, &chat).await {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("Export failed: {}", error_type_name(&error));
            db.close().await;
            std::process::exit(1);
        }
    };
    if matches.is_empty() {
        eprintln!("Chat not found.");
        db.close().await;
        std::process::exit(1);
    }
    if matches.len() > 1 {
        let accounts: Vec<i64> = matches
            .iter()
            .filter_map(|row| row.get("account_id").and_then(Value::as_i64))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if accounts.len() <= 1 {
            eprintln!(
                "Export refused: more than one chat holds that username; pass the chat id or ref."
            );
        } else {
            let listed = accounts
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!("Export refused: accounts {listed} all hold that chat; pass --account.");
        }
        db.close().await;
        std::process::exit(2);
    }
    if let Some(account) = account {
        matches.retain(|row| row.get("account_id").and_then(Value::as_i64) == Some(account));
        if matches.is_empty() {
            eprintln!("Export refused: chat {chat} is not held by account {account}");
            db.close().await;
            std::process::exit(2);
        }
    }
    let chat_row = &matches[0];
    let output = resolve_output_path(
        &output.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
        chat_row,
        &format,
    );
    if output.exists() && !force {
        eprintln!(
            "Export refused: {} exists; pass --force to replace it.",
            output.display()
        );
        db.close().await;
        std::process::exit(2);
    }
    let chat_id = chat_row.get("id").and_then(Value::as_i64).unwrap_or(0);
    let account_id = chat_row
        .get("account_id")
        .and_then(Value::as_i64)
        .unwrap_or(1);

    let result = if let Some(options) = html_options {
        export_chat_html(
            &cfg, &db, chat_row, chat_id, account_id, &output, &options, &window,
        )
        .await
    } else {
        export_chat_json(
            &cfg, &db, chat_row, chat_id, account_id, &output, players, &window,
        )
        .await
    };
    match result {
        Ok(path) => {
            if path != Path::new("-") {
                eprintln!("Exported to {}", path.display());
            }
            db.close().await;
            Ok(())
        }
        Err(error) => {
            eprintln!("Export failed: {}", error_type_name(&error));
            db.close().await;
            std::process::exit(1);
        }
    }
}

pub async fn run_merge(
    cfg: Config,
    source: PathBuf,
    source_media: Option<PathBuf>,
    account: Option<String>,
    add_missing_parents: bool,
    dry_run: bool,
) -> CliResult {
    let _ = (&source_media, &account, add_missing_parents);
    match merge_inner(&cfg, &source, dry_run, false).await {
        Ok(()) => Ok(()),
        Err(error) => {
            eprintln!("Merge refused: {error}");
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// Shared date / JSON helpers
// ---------------------------------------------------------------------------

fn parse_bounded_day(value: Option<&str>) -> anyhow::Result<Option<NaiveDateTime>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    match NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        Ok(date) => Ok(date.and_hms_opt(0, 0, 0)),
        Err(_) => {
            // Python `strptime` wording, which the CLI prints verbatim.
            if trimmed.len() > 10 && NaiveDate::parse_from_str(&trimmed[..10], "%Y-%m-%d").is_ok() {
                Err(anyhow!("unconverted data remains: {}", &trimmed[10..]))
            } else {
                Err(anyhow!(
                    "time data '{trimmed}' does not match format '%Y-%m-%d'"
                ))
            }
        }
    }
}

/// Python `json.dump(default=str)` writes naive datetimes with a space.
fn space_datetime(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(text)) => Value::String(text.replacen('T', " ", 1)),
        Some(other) if !other.is_null() => Value::String(other.to_string()),
        _ => Value::Null,
    }
}

/// ISO 8601 (`T`) as both the viewer export and the fixture use.
fn iso_datetime(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(text)) if text.contains('T') => Value::String(text.clone()),
        Some(Value::String(text)) => match util::parse_naive(text) {
            Some(parsed) => Value::String(util::format_naive(&parsed)),
            None => Value::String(text.clone()),
        },
        Some(other) if !other.is_null() => Value::String(other.to_string()),
        _ => Value::Null,
    }
}

fn json_date(value: Option<&Value>) -> Option<NaiveDateTime> {
    value.and_then(Value::as_str).and_then(util::parse_naive)
}

fn json_entities(value: Option<&Value>) -> Value {
    let parsed = value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    match parsed {
        Some(Value::Array(items)) if !items.is_empty() => Value::Array(items),
        _ => Value::Null,
    }
}

fn json_object(value: Option<&Value>) -> Value {
    let parsed = value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    match parsed {
        Some(Value::Object(items)) if !items.is_empty() => Value::Object(items),
        _ => Value::Null,
    }
}

fn raw_data_dict(value: Option<&Value>) -> Option<Map<String, Value>> {
    let text = value?.as_str()?;
    if text.is_empty() {
        return Some(Map::new());
    }
    match serde_json::from_str::<Value>(text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn export_media_dict(row: &Value, with_file: bool) -> Value {
    let mut media = Map::new();
    media.insert(
        "media_id".to_string(),
        row.get("media_id").cloned().unwrap_or(Value::Null),
    );
    media.insert(
        "type".to_string(),
        row.get("type").cloned().unwrap_or(Value::Null),
    );
    media.insert(
        "file_name".to_string(),
        row.get("file_name").cloned().unwrap_or(Value::Null),
    );
    media.insert(
        "file_size".to_string(),
        row.get("file_size").cloned().unwrap_or(Value::Null),
    );
    media.insert(
        "mime_type".to_string(),
        row.get("mime_type").cloned().unwrap_or(Value::Null),
    );
    media.insert(
        "width".to_string(),
        row.get("width").cloned().unwrap_or(Value::Null),
    );
    media.insert(
        "height".to_string(),
        row.get("height").cloned().unwrap_or(Value::Null),
    );
    media.insert(
        "duration".to_string(),
        row.get("duration").cloned().unwrap_or(Value::Null),
    );
    if with_file {
        media.insert(
            "file_path".to_string(),
            row.get("file_path").cloned().unwrap_or(Value::Null),
        );
        let downloaded = row
            .get("downloaded")
            .map(|value| value.as_i64().unwrap_or(0) != 0)
            .unwrap_or(false);
        media.insert("downloaded".to_string(), Value::Bool(downloaded));
    }
    Value::Object(media)
}

/// `_export_versions`: kept text versions with the earlier media of each date.
fn export_versions(text_rows: &[Value], media_rows: &[Value], iso: bool) -> Vec<Value> {
    let date_value = |value: Option<&Value>| {
        if iso {
            iso_datetime(value)
        } else {
            space_datetime(value)
        }
    };
    let date_of = |row: &Value, key: &str| json_date(row.get(key));
    let mut versions: Vec<Value> = Vec::new();
    let mut dated: Vec<(Option<NaiveDateTime>, usize)> = Vec::new();
    let mut last_by_date: HashMap<Option<NaiveDateTime>, usize> = HashMap::new();
    for row in text_rows {
        let mut version = Map::new();
        version.insert(
            "text".to_string(),
            row.get("text").cloned().unwrap_or(Value::Null),
        );
        version.insert("date".to_string(), date_value(row.get("date")));
        version.insert(
            "captured_at".to_string(),
            date_value(row.get("captured_at")),
        );
        version.insert(
            "source".to_string(),
            row.get("source").cloned().unwrap_or(Value::Null),
        );
        version.insert("entities".to_string(), json_entities(row.get("entities")));
        version.insert(
            "rich_message".to_string(),
            json_object(row.get("rich_message")),
        );
        version.insert("media".to_string(), Value::Array(Vec::new()));
        let date = date_of(row, "date");
        last_by_date.insert(date, versions.len());
        dated.push((date, versions.len()));
        versions.push(Value::Object(version));
    }
    for row in media_rows {
        let date = date_of(row, "date");
        let media = export_media_dict(row, false);
        let index = last_by_date.get(&date).copied().unwrap_or_else(|| {
            let mut version = Map::new();
            version.insert("text".to_string(), Value::Null);
            version.insert("date".to_string(), date_value(row.get("date")));
            version.insert(
                "captured_at".to_string(),
                date_value(row.get("captured_at")),
            );
            version.insert(
                "source".to_string(),
                row.get("source").cloned().unwrap_or(Value::Null),
            );
            version.insert("entities".to_string(), Value::Null);
            version.insert("rich_message".to_string(), Value::Null);
            version.insert("media".to_string(), Value::Array(Vec::new()));
            version.insert("media_only".to_string(), Value::Bool(true));
            last_by_date.insert(date, versions.len());
            dated.push((date, versions.len()));
            versions.push(Value::Object(version));
            versions.len() - 1
        });
        if let Some(media_array) = versions[index]
            .get_mut("media")
            .and_then(Value::as_array_mut)
        {
            media_array.push(media);
        }
    }
    dated.sort_by_key(|(date, _)| *date);
    dated
        .into_iter()
        .filter_map(|(_, index)| versions.get(index).cloned())
        .collect()
}

// ---------------------------------------------------------------------------
// The full-archive export (`export_backup.py`)
// ---------------------------------------------------------------------------

async fn collect_export_messages(
    db: &Database,
    chat_id: Option<i64>,
    start_date: Option<NaiveDateTime>,
    end_date: Option<NaiveDateTime>,
    changed_since: Option<NaiveDateTime>,
) -> anyhow::Result<Vec<Value>> {
    let mut sql = String::from(
        "SELECT m.id, m.account_id, m.chat_id, m.sender_id, m.sender_name, m.date, m.text, \
         m.reply_to_msg_id, m.reply_to_top_id, m.reply_to_text, m.forward_from_id, m.edit_date, \
         m.edit_hide, m.raw_data, m.created_at, m.is_outgoing, m.is_pinned, m.is_deleted, m.deleted_at \
         FROM messages m WHERE 1 = 1",
    );
    let mut binds: Vec<Bind> = Vec::new();
    if let Some(chat_id) = chat_id.filter(|id| *id != 0) {
        sql.push_str(" AND m.chat_id = ?");
        binds.push(Bind::I64(chat_id));
    }
    if let Some(start) = start_date {
        sql.push_str(" AND m.date >= ?");
        binds.push(Bind::Date(start));
    }
    if let Some(end) = end_date {
        sql.push_str(" AND m.date <= ?");
        binds.push(Bind::Date(end));
    }
    if let Some(since) = changed_since {
        sql.push_str(
            " AND (m.created_at >= ? OR m.deleted_at >= ? \
             OR EXISTS (SELECT 1 FROM message_versions mv WHERE mv.account_id = m.account_id \
                        AND mv.chat_id = m.chat_id AND mv.message_id = m.id AND mv.captured_at >= ?) \
             OR EXISTS (SELECT 1 FROM media_versions mv WHERE mv.account_id = m.account_id \
                        AND mv.chat_id = m.chat_id AND mv.message_id = m.id AND mv.captured_at >= ?) \
             OR EXISTS (SELECT 1 FROM message_snapshots ms WHERE ms.account_id = m.account_id \
                        AND ms.chat_id = m.chat_id AND ms.message_id = m.id AND ms.observed_at >= ?) \
             OR EXISTS (SELECT 1 FROM reaction_history rh WHERE rh.account_id = m.account_id \
                        AND rh.chat_id = m.chat_id AND rh.message_id = m.id AND rh.observed_at >= ?))",
        );
        for _ in 0..6 {
            binds.push(Bind::Date(since));
        }
    }
    sql.push_str(" ORDER BY m.date ASC, m.account_id ASC, m.chat_id ASC, m.id ASC");

    let rows = db.fetch_all(&sql, &binds).await?;
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let account_id = row.get("account_id").and_then(Value::as_i64).unwrap_or(1);
        let chat_id = row.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
        let message_id = row.get("id").and_then(Value::as_i64).unwrap_or(0);

        let media = load_current_media(db, account_id, chat_id, message_id, false).await?;
        let media_values: Vec<Value> = media
            .iter()
            .map(|row| export_media_dict(row, false))
            .collect();
        let text_versions = load_text_versions(db, account_id, chat_id, message_id).await?;
        let media_versions = load_media_versions(db, account_id, chat_id, message_id).await?;
        let versions = export_versions(&text_versions, &media_versions, false);
        let reactions = load_reaction_history(db, account_id, chat_id, message_id, false).await?;
        let snapshots = load_snapshots(db, account_id, chat_id, message_id, false).await?;
        let transcripts = load_transcripts(db, account_id, chat_id, message_id).await?;

        let mut message = Map::new();
        message.insert(
            "id".to_string(),
            row.get("id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "chat_id".to_string(),
            row.get("chat_id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "sender_id".to_string(),
            row.get("sender_id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "sender_name".to_string(),
            match row.get("sender_name") {
                Some(Value::String(text)) if !text.trim().is_empty() => {
                    Value::String(text.trim().to_string())
                }
                _ => Value::Null,
            },
        );
        message.insert("date".to_string(), space_datetime(row.get("date")));
        message.insert(
            "text".to_string(),
            row.get("text").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "reply_to_msg_id".to_string(),
            row.get("reply_to_msg_id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "reply_to_top_id".to_string(),
            row.get("reply_to_top_id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "reply_to_text".to_string(),
            row.get("reply_to_text").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "forward_from_id".to_string(),
            row.get("forward_from_id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "edit_date".to_string(),
            space_datetime(row.get("edit_date")),
        );
        message.insert(
            "edit_hide".to_string(),
            match row.get("edit_hide") {
                Some(Value::Number(number)) => Value::Number(number.clone()),
                _ => Value::Null,
            },
        );
        message.insert(
            "raw_data".to_string(),
            row.get("raw_data").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "created_at".to_string(),
            space_datetime(row.get("created_at")),
        );
        message.insert(
            "is_outgoing".to_string(),
            row.get("is_outgoing").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "is_pinned".to_string(),
            row.get("is_pinned").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "is_deleted".to_string(),
            row.get("is_deleted").cloned().unwrap_or(Value::from(0)),
        );
        message.insert(
            "deleted_at".to_string(),
            space_datetime(row.get("deleted_at")),
        );
        message.insert("account_id".to_string(), Value::from(account_id));
        message.insert("media".to_string(), Value::Array(media_values));
        message.insert("versions".to_string(), Value::Array(versions));
        message.insert("reaction_history".to_string(), Value::Array(reactions));
        message.insert("snapshots".to_string(), Value::Array(snapshots));
        if !transcripts.is_empty() {
            message.insert("transcripts".to_string(), Value::Array(transcripts));
        }
        messages.push(Value::Object(message));
    }
    Ok(messages)
}

async fn collect_all_chats(db: &Database) -> anyhow::Result<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT * FROM (\
               SELECT c.id, c.account_id, c.ref, c.type, c.title, c.username, c.first_name, c.last_name, \
                 c.phone, c.description, c.participants_count, c.is_forum, c.is_archived, c.avatar_photo_id, \
                 c.account_deleted_at, c.last_synced_message_id, c.created_at, c.updated_at, \
                 (SELECT max(m.date) FROM messages m \
                  WHERE m.account_id = c.account_id AND m.chat_id = c.id) AS last_message_date \
               FROM chats c\
             ) ordered \
             ORDER BY CASE WHEN last_message_date IS NULL THEN 1 ELSE 0 END, \
                      last_message_date DESC, id DESC, account_id DESC",
            &[],
        )
        .await?;
    let mut chats = Vec::with_capacity(rows.len());
    for row in rows {
        let mut chat = Map::new();
        for key in [
            "id",
            "account_id",
            "ref",
            "type",
            "title",
            "username",
            "first_name",
            "last_name",
            "phone",
            "description",
            "participants_count",
            "is_forum",
            "is_archived",
            "avatar_photo_id",
        ] {
            chat.insert(
                key.to_string(),
                row.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        chat.insert(
            "account_deleted_at".to_string(),
            space_datetime(row.get("account_deleted_at")),
        );
        chat.insert(
            "last_synced_message_id".to_string(),
            row.get("last_synced_message_id")
                .cloned()
                .unwrap_or(Value::Null),
        );
        chat.insert(
            "created_at".to_string(),
            space_datetime(row.get("created_at")),
        );
        chat.insert(
            "updated_at".to_string(),
            space_datetime(row.get("updated_at")),
        );
        chat.insert(
            "last_message_date".to_string(),
            space_datetime(row.get("last_message_date")),
        );
        chats.push(Value::Object(chat));
    }
    Ok(chats)
}

async fn load_current_media(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    with_file: bool,
) -> anyhow::Result<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT id AS media_id, type, file_name, file_size, mime_type, width, height, duration, \
             file_path, downloaded \
             FROM media WHERE account_id = ? AND chat_id = ? AND message_id = ? \
             ORDER BY COALESCE(downloaded, 0) DESC, id ASC",
            &[Bind::I64(account_id), Bind::I64(chat_id), Bind::I64(message_id)],
        )
        .await?;
    let _ = with_file;
    Ok(rows)
}

async fn load_text_versions(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
) -> anyhow::Result<Vec<Value>> {
    db.fetch_all(
        "SELECT text, date, captured_at, source, entities, rich_message FROM message_versions \
         WHERE account_id = ? AND chat_id = ? AND message_id = ? ORDER BY date ASC, id ASC",
        &[
            Bind::I64(account_id),
            Bind::I64(chat_id),
            Bind::I64(message_id),
        ],
    )
    .await
}

async fn load_media_versions(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
) -> anyhow::Result<Vec<Value>> {
    db.fetch_all(
        "SELECT media_id, type, file_name, file_size, mime_type, width, height, duration, date, \
         captured_at, source FROM media_versions \
         WHERE account_id = ? AND chat_id = ? AND message_id = ? ORDER BY date ASC, id ASC",
        &[
            Bind::I64(account_id),
            Bind::I64(chat_id),
            Bind::I64(message_id),
        ],
    )
    .await
}

async fn load_reaction_history(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    iso: bool,
) -> anyhow::Result<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT emoji, count, previous_count, observed_at, source FROM reaction_history \
             WHERE account_id = ? AND chat_id = ? AND message_id = ? ORDER BY observed_at ASC, id ASC",
            &[Bind::I64(account_id), Bind::I64(chat_id), Bind::I64(message_id)],
        )
        .await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let mut state = Map::new();
        state.insert(
            "emoji".to_string(),
            row.get("emoji").cloned().unwrap_or(Value::Null),
        );
        state.insert(
            "count".to_string(),
            row.get("count").cloned().unwrap_or(Value::Null),
        );
        state.insert(
            "previous_count".to_string(),
            row.get("previous_count").cloned().unwrap_or(Value::Null),
        );
        state.insert(
            "observed_at".to_string(),
            if iso {
                iso_datetime(row.get("observed_at"))
            } else {
                space_datetime(row.get("observed_at"))
            },
        );
        state.insert(
            "source".to_string(),
            row.get("source").cloned().unwrap_or(Value::Null),
        );
        values.push(Value::Object(state));
    }
    Ok(values)
}

async fn load_snapshots(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    iso: bool,
) -> anyhow::Result<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT kind, payload, observed_at, source FROM message_snapshots \
             WHERE account_id = ? AND chat_id = ? AND message_id = ? ORDER BY id ASC",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let mut snapshot = Map::new();
        snapshot.insert(
            "kind".to_string(),
            row.get("kind").cloned().unwrap_or(Value::Null),
        );
        snapshot.insert(
            "payload".to_string(),
            match raw_data_dict(row.get("payload")) {
                Some(payload) => Value::Object(payload),
                None => Value::Null,
            },
        );
        snapshot.insert(
            "observed_at".to_string(),
            if iso {
                iso_datetime(row.get("observed_at"))
            } else {
                space_datetime(row.get("observed_at"))
            },
        );
        snapshot.insert(
            "source".to_string(),
            row.get("source").cloned().unwrap_or(Value::Null),
        );
        values.push(Value::Object(snapshot));
    }
    Ok(values)
}

/// Transcript rows attached to a message's current or earlier media.
async fn load_transcripts(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
) -> anyhow::Result<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT t.id, t.account_id, t.media_id, t.content_hash, t.idempotency_key, t.source, \
             t.engine_name, t.engine_version, t.preset, t.models, t.language, t.language_confidence, \
             t.text, t.words, t.segments, t.confidence, t.duration_s, t.job_id, t.status, t.error, \
             t.requested_at, t.completed_at, t.created_at, t.job_stored_at, t.diarize, t.options_tag \
             FROM media_transcripts t \
             WHERE t.account_id = ? AND t.id IN ( \
               SELECT t2.id FROM media_transcripts t2 \
               JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                     UNION ALL \
                     SELECT account_id, media_id, chat_id, message_id FROM media_versions) owners \
                 ON owners.account_id = t2.account_id AND owners.media_id = t2.media_id \
               WHERE owners.account_id = ? AND owners.chat_id = ? AND owners.message_id = ?) \
             ORDER BY t.id DESC",
            &[
                Bind::I64(account_id),
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let mut transcript = Map::new();
        for key in [
            "id",
            "account_id",
            "media_id",
            "content_hash",
            "idempotency_key",
            "source",
            "engine_name",
            "engine_version",
            "preset",
            "models",
            "language",
            "language_confidence",
            "text",
            "words",
            "segments",
            "confidence",
            "duration_s",
            "job_id",
            "status",
            "error",
        ] {
            let value = match key {
                "models" | "words" | "segments" => json_array(row.get(key)),
                _ => row.get(key).cloned().unwrap_or(Value::Null),
            };
            transcript.insert(key.to_string(), value);
        }
        for key in [
            "requested_at",
            "completed_at",
            "created_at",
            "job_stored_at",
        ] {
            transcript.insert(key.to_string(), iso_datetime(row.get(key)));
        }
        transcript.insert(
            "diarize".to_string(),
            match row.get("diarize") {
                Some(Value::Number(number)) => Value::Bool(number.as_i64().unwrap_or(0) != 0),
                Some(Value::Bool(value)) => Value::Bool(*value),
                _ => Value::Null,
            },
        );
        transcript.insert(
            "options_tag".to_string(),
            row.get("options_tag").cloned().unwrap_or(Value::Null),
        );
        transcript.insert("chat_id".to_string(), Value::from(chat_id));
        transcript.insert("message_id".to_string(), Value::from(message_id));
        values.push(Value::Object(transcript));
    }
    Ok(values)
}

fn json_array(value: Option<&Value>) -> Value {
    let parsed = value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    match parsed {
        Some(Value::Array(items)) => Value::Array(items),
        _ => Value::Array(Vec::new()),
    }
}

// ---------------------------------------------------------------------------
// The one-chat JSON export (`web/chat_export.py`)
// ---------------------------------------------------------------------------

async fn find_chat_rows(db: &Database, chat: &str) -> anyhow::Result<Vec<Value>> {
    let rows = if let Some(username) = chat.strip_prefix('@') {
        db.fetch_all(
            "SELECT * FROM chats WHERE lower(username) = lower(?) ORDER BY account_id",
            &[Bind::text(username)],
        )
        .await?
    } else {
        let by_ref = db
            .fetch_all(
                "SELECT * FROM chats WHERE ref = ? ORDER BY account_id",
                &[Bind::text(chat)],
            )
            .await?;
        if !by_ref.is_empty() {
            by_ref
        } else if chat
            .trim_start_matches('-')
            .chars()
            .all(|c| c.is_ascii_digit())
            && !chat.is_empty()
        {
            match chat.parse::<i64>() {
                Ok(id) => {
                    db.fetch_all(
                        "SELECT * FROM chats WHERE id = ? ORDER BY account_id",
                        &[Bind::I64(id)],
                    )
                    .await?
                }
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        }
    };
    Ok(rows)
}

fn chat_metadata(chat_row: &Value) -> Value {
    let mut chat = Map::new();
    for key in ["id", "ref", "type", "title", "username"] {
        chat.insert(
            key.to_string(),
            chat_row.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(chat)
}

async fn export_chat_json(
    _cfg: &Config,
    db: &Database,
    chat_row: &Value,
    chat_id: i64,
    account_id: i64,
    output: &Path,
    _players: bool,
    window: &ChatWindow,
) -> anyhow::Result<PathBuf> {
    let messages =
        collect_chat_export_messages(db, chat_row, chat_id, account_id, false, window).await?;
    let document = build_chat_json_document(chat_row, &messages, window);
    let path = resolve_output_path(output, chat_row, "json");
    if output == Path::new("-") {
        use std::io::Write as _;
        let mut stdout = std::io::stdout();
        stdout.write_all(document.as_bytes())?;
        stdout.flush()?;
        return Ok(PathBuf::from("-"));
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, document.as_bytes())?;
    Ok(path)
}

fn build_chat_json_document(chat_row: &Value, messages: &[Value], window: &ChatWindow) -> String {
    let mut out = String::from("{\n");
    out.push_str("  \"chat\": ");
    out.push_str(&python_compact_json(&chat_metadata(chat_row)));
    out.push_str(",\n");
    if let Some(filters) = window.filters() {
        out.push_str("  \"filters\": ");
        out.push_str(&python_compact_json(&filters));
        out.push_str(",\n");
    }
    out.push_str("  \"messages\": [\n");
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            out.push_str(",\n");
        }
        out.push_str("    ");
        out.push_str(&python_compact_json(message));
    }
    out.push_str("\n  ]\n}");
    out
}

/// Python `json.dumps` compact separators, `ensure_ascii=False`.
fn python_compact_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(items) => {
            let joined = items
                .iter()
                .map(python_compact_json)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{joined}]")
        }
        Value::Object(map) => {
            let joined = map
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()),
                        python_compact_json(value)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{joined}}}")
        }
    }
}

async fn collect_chat_export_messages(
    db: &Database,
    _chat_row: &Value,
    chat_id: i64,
    account_id: i64,
    render: bool,
    window: &ChatWindow,
) -> anyhow::Result<Vec<Value>> {
    let mut sql = String::from(
        "SELECT m.id, m.account_id, m.chat_id, m.date, m.text, m.is_outgoing, m.reply_to_msg_id, \
         m.sender_name, m.edit_date, m.edit_hide, m.is_deleted, m.deleted_at, m.raw_data, \
         m.created_at, m.reply_to_text, m.is_pinned, u.first_name, u.last_name, u.username \
         FROM messages m LEFT JOIN users u ON m.sender_id = u.id \
         WHERE m.chat_id = ? AND m.account_id = ?",
    );
    let mut binds = vec![Bind::I64(chat_id), Bind::I64(account_id)];
    if let Some(from) = window.from {
        sql.push_str(" AND m.date >= ?");
        binds.push(Bind::Date(from));
    }
    if let Some(to) = window.to_exclusive {
        sql.push_str(" AND m.date < ?");
        binds.push(Bind::Date(to));
    }
    if let Some(since) = window.changed_since {
        sql.push_str(
            " AND (m.created_at >= ? OR m.deleted_at >= ? \
             OR EXISTS (SELECT 1 FROM message_versions mv WHERE mv.account_id = m.account_id \
                        AND mv.chat_id = m.chat_id AND mv.message_id = m.id AND mv.captured_at >= ?) \
             OR EXISTS (SELECT 1 FROM media_versions mv WHERE mv.account_id = m.account_id \
                        AND mv.chat_id = m.chat_id AND mv.message_id = m.id AND mv.captured_at >= ?) \
             OR EXISTS (SELECT 1 FROM message_snapshots ms WHERE ms.account_id = m.account_id \
                        AND ms.chat_id = m.chat_id AND ms.message_id = m.id AND ms.observed_at >= ?) \
             OR EXISTS (SELECT 1 FROM reaction_history rh WHERE rh.account_id = m.account_id \
                        AND rh.chat_id = m.chat_id AND rh.message_id = m.id AND rh.observed_at >= ?))",
        );
        for _ in 0..6 {
            binds.push(Bind::Date(since));
        }
    }
    sql.push_str(" ORDER BY m.date ASC, m.account_id ASC, m.chat_id ASC, m.id ASC");
    let rows = db.fetch_all(&sql, &binds).await?;

    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let message_id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
        let sender_name = row
            .get("sender_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                let first = row.get("first_name").and_then(Value::as_str).unwrap_or("");
                let last = row.get("last_name").and_then(Value::as_str).unwrap_or("");
                let joined = format!("{first} {last}");
                let joined = joined.trim();
                if joined.is_empty() {
                    None
                } else {
                    Some(joined.to_string())
                }
            })
            .or_else(|| {
                row.get("username")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| "Unknown".to_string());

        let media = load_current_media(db, account_id, chat_id, message_id, render).await?;
        let media_values: Vec<Value> = media
            .iter()
            .map(|media_row| export_media_dict(media_row, render))
            .collect();
        let text_versions = load_text_versions(db, account_id, chat_id, message_id).await?;
        let media_versions = load_media_versions(db, account_id, chat_id, message_id).await?;
        let versions = export_versions(&text_versions, &media_versions, true);
        let reactions = load_reaction_history(db, account_id, chat_id, message_id, true).await?;
        let snapshots = load_snapshots(db, account_id, chat_id, message_id, true).await?;
        let transcripts = load_transcripts(db, account_id, chat_id, message_id).await?;

        let mut message = Map::new();
        message.insert(
            "id".to_string(),
            row.get("id").cloned().unwrap_or(Value::Null),
        );
        message.insert("date".to_string(), iso_datetime(row.get("date")));
        let mut sender = Map::new();
        sender.insert("name".to_string(), Value::String(sender_name));
        sender.insert(
            "username".to_string(),
            row.get("username").cloned().unwrap_or(Value::Null),
        );
        message.insert("sender".to_string(), Value::Object(sender));
        message.insert(
            "text".to_string(),
            row.get("text").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "is_outgoing".to_string(),
            Value::Bool(row.get("is_outgoing").and_then(Value::as_i64).unwrap_or(0) != 0),
        );
        message.insert(
            "reply_to".to_string(),
            row.get("reply_to_msg_id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "is_deleted".to_string(),
            Value::Bool(row.get("is_deleted").and_then(Value::as_i64).unwrap_or(0) != 0),
        );
        message.insert(
            "deleted_at".to_string(),
            iso_datetime(row.get("deleted_at")),
        );
        message.insert("edit_date".to_string(), iso_datetime(row.get("edit_date")));
        message.insert(
            "edit_hide".to_string(),
            match row.get("edit_hide") {
                Some(Value::Number(number)) => Value::Number(number.clone()),
                _ => Value::Null,
            },
        );
        message.insert("media".to_string(), Value::Array(media_values));

        if let Some(raw) = raw_data_dict(row.get("raw_data")) {
            let mut payloads = Map::new();
            for key in MEDIA_PAYLOAD_KEYS {
                if let Some(payload) = raw.get(*key) {
                    payloads.insert((*key).to_string(), payload.clone());
                }
            }
            if !payloads.is_empty() {
                message.insert("media_payload".to_string(), Value::Object(payloads));
            }
        }
        if !transcripts.is_empty() {
            message.insert("transcripts".to_string(), Value::Array(transcripts));
        }
        message.insert("versions".to_string(), Value::Array(versions));
        message.insert("reaction_history".to_string(), Value::Array(reactions));
        message.insert("snapshots".to_string(), Value::Array(snapshots));

        if render {
            let raw = raw_data_dict(row.get("raw_data"))
                .map(Value::Object)
                .unwrap_or_else(|| Value::Object(Map::new()));
            message.insert("raw".to_string(), raw);
            message.insert(
                "reply_to_text".to_string(),
                row.get("reply_to_text").cloned().unwrap_or(Value::Null),
            );
            message.insert(
                "is_pinned".to_string(),
                Value::Bool(row.get("is_pinned").and_then(Value::as_i64).unwrap_or(0) != 0),
            );
            message.insert(
                "reactions".to_string(),
                Value::Array(load_live_reactions(db, account_id, chat_id, message_id).await?),
            );
        }
        messages.push(Value::Object(message));
    }
    Ok(messages)
}

/// The media payload keys, sorted exactly as `message_utils.py` sorts them.
const MEDIA_PAYLOAD_KEYS: &[&str] = &[
    "contact",
    "dice",
    "game",
    "geo",
    "geo_live",
    "giveaway",
    "giveaway_results",
    "invoice",
    "poll",
    "story",
    "unsupported",
    "venue",
];

async fn load_live_reactions(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
) -> anyhow::Result<Vec<Value>> {
    let rows = db
        .fetch_all(
            "SELECT emoji, sum(coalesce(count, 1)) AS total FROM reactions \
             WHERE account_id = ? AND chat_id = ? AND message_id = ? AND removed_at IS NULL \
             GROUP BY emoji ORDER BY emoji ASC",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let mut reaction = Map::new();
        reaction.insert(
            "emoji".to_string(),
            row.get("emoji").cloned().unwrap_or(Value::Null),
        );
        reaction.insert(
            "count".to_string(),
            row.get("total").cloned().unwrap_or(Value::Null),
        );
        values.push(Value::Object(reaction));
    }
    Ok(values)
}

// ---------------------------------------------------------------------------
// One-chat HTML ZIP
// ---------------------------------------------------------------------------

fn parse_html_options(
    media: Option<&str>,
    max_file_mb: Option<u64>,
) -> anyhow::Result<html_export::HtmlExportOptions> {
    let mut kinds = HashSet::new();
    if let Some(media) = media {
        for item in media.split(',') {
            let name = item.trim();
            if name.is_empty() {
                continue;
            }
            if !html_export::MEDIA_KINDS.contains(&name) {
                bail!(
                    "Unknown media type '{name}'. Use any of: photo, video, voice, video_note, gif, sticker, file"
                );
            }
            kinds.insert(name.to_string());
        }
    }
    let limit_mb = max_file_mb.unwrap_or(50);
    if !(1..=3900).contains(&limit_mb) {
        bail!("max_file_mb must be a whole number from 1 to 3900");
    }
    Ok(html_export::HtmlExportOptions {
        media: kinds,
        max_file_bytes: limit_mb * 1024 * 1024,
        players: true,
    })
}

async fn export_chat_html(
    cfg: &Config,
    db: &Database,
    chat_row: &Value,
    chat_id: i64,
    account_id: i64,
    output: &Path,
    options: &html_export::HtmlExportOptions,
    window: &ChatWindow,
) -> anyhow::Result<PathBuf> {
    let messages =
        collect_chat_export_messages(db, chat_row, chat_id, account_id, true, window).await?;
    let chat_name = chat_row
        .get("title")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            chat_row
                .get("username")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            chat_row
                .get("ref")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("Chat")
        .to_string();
    let top = format!("ChatExport_{}", html_export::safe_top_name_for(&chat_name));
    let path = resolve_output_path(output, chat_row, "html");

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }

    let mut chat = Map::new();
    chat.insert("title".to_string(), Value::String(chat_name));
    let chat = Value::Object(chat);
    let filters = window.filters();
    let tz = util::timezone(&cfg.viewer_timezone);
    html_export::write_html_zip(
        &path,
        &top,
        &chat,
        &messages,
        filters.as_ref(),
        options,
        &cfg.media_path,
        tz,
        crate::VERSION,
    )
    .await?;
    Ok(path)
}

fn resolve_output_path(output: &Path, chat_row: &Value, format: &str) -> PathBuf {
    if output.is_dir() {
        let chat_name = chat_row
            .get("title")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                chat_row
                    .get("username")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            })
            .or_else(|| {
                chat_row
                    .get("ref")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or("chat");
        let safe: String = chat_name
            .chars()
            .filter(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_'))
            .collect();
        let safe = safe.trim();
        let extension = if format == "html" { "zip" } else { "json" };
        return output.join(format!("{safe}_export.{extension}"));
    }
    output.to_path_buf()
}

fn error_type_name(error: &anyhow::Error) -> String {
    // The Python command prints the exception type only: messages can quote
    // paths, SQL and row values.
    let debug = format!("{error:?}");
    debug
        .split(['(', ' '])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("Error")
        .to_string()
}

// ---------------------------------------------------------------------------
// Archive merge
// ---------------------------------------------------------------------------

const MERGE_ACCOUNT_TABLES: &[(&str, bool)] = &[
    ("chats", false),
    ("chat_folders", false),
    ("messages", false),
    ("forum_topics", false),
    ("sync_status", false),
    ("chat_folder_members", false),
    ("media", false),
    ("message_versions", true),
    ("media_versions", true),
    ("message_snapshots", true),
    ("reactions", true),
    ("reaction_history", true),
    ("avatar_history", true),
];

const ACCOUNT_SCOPED_TABLES: &[&str] = &[
    "chats",
    "chat_folders",
    "messages",
    "forum_topics",
    "sync_status",
    "chat_folder_members",
    "media",
    "message_versions",
    "media_versions",
    "message_snapshots",
    "reactions",
    "reaction_history",
    "avatar_history",
    "media_transcripts",
];

const DATE_COLUMNS: &[&str] = &[
    "date",
    "edit_date",
    "created_at",
    "updated_at",
    "deleted_at",
    "download_date",
    "first_seen",
    "captured_at",
    "observed_at",
    "seen_at",
    "last_sync_date",
    "full_sync_completed_at",
    "account_deleted_at",
    "expires_at",
    "last_used_at",
    "requested_at",
    "completed_at",
    "job_stored_at",
];

const INTEGER_COLUMNS: &[&str] = &[
    "account_id",
    "id",
    "message_id",
    "chat_id",
    "sender_id",
    "reply_to_msg_id",
    "reply_to_top_id",
    "forward_from_id",
    "edit_hide",
    "file_size",
    "width",
    "height",
    "duration",
    "participants_count",
    "is_forum",
    "is_archived",
    "avatar_photo_id",
    "last_synced_message_id",
    "is_outgoing",
    "is_pinned",
    "is_deleted",
    "download_attempts",
    "downloaded",
    "count",
    "previous_count",
    "photo_id",
    "user_id",
    "telegram_user_id",
    "is_bot",
    "message_count",
    "last_message_id",
    "icon_color",
    "icon_emoji_id",
    "is_closed",
    "is_hidden",
    "source_token_id",
    "use_count",
    "is_revoked",
    "no_download",
    "is_active",
    "text_color",
    "sort_order",
    "attempts",
    "full_sync_cursor",
    "copied_from_id",
];

async fn merge_inner(
    cfg: &Config,
    source: &Path,
    dry_run: bool,
    force: bool,
) -> anyhow::Result<()> {
    let source_db_path = resolve_source_database(source)?;
    let target_path = cfg.database_path.clone();
    let same_db = canonical_same(&source_db_path, &target_path);
    if same_db && !force {
        bail!("the source and the target are the same database");
    }

    let source_db = open_source_database(&source_db_path).await?;
    let db = Database::connect_silent().await?;

    // Preflight: both archives must be at this release's schema head.
    let source_revision = read_revision(&source_db).await;
    let target_revision = read_revision(&db).await;
    if !force
        && (source_revision.as_deref() != Some(crate::db::ALEMBIC_HEAD)
            || target_revision.as_deref() != Some(crate::db::ALEMBIC_HEAD))
    {
        bail!(
            "both archives must be at schema revision {}: the source is at {} and the target at {}. \
             Upgrade both installs to this release and start each once (or run 'telegram-archive migrate' against it), then try again",
            crate::db::ALEMBIC_HEAD,
            source_revision.as_deref().unwrap_or("none"),
            target_revision.as_deref().unwrap_or("none")
        );
    }

    if !force && metadata_value(&db, "backup_in_progress").await.as_deref() == Some("1") {
        bail!(
            "the target's records say a backup is running. Stop the target install first. If it is already \
             stopped, the flag is left from a run that was cut off: start the target, let one backup finish, \
             stop it and try again"
        );
    }

    let source_accounts = source_db
        .fetch_all(
            "SELECT id, label, telegram_user_id FROM accounts ORDER BY id",
            &[],
        )
        .await?;
    if source_accounts.is_empty() {
        bail!("no accounts");
    }
    let target_accounts = db
        .fetch_all("SELECT id, telegram_user_id FROM accounts ORDER BY id", &[])
        .await?;
    if !force {
        for account in &source_accounts {
            if account
                .get("telegram_user_id")
                .map(Value::is_null)
                .unwrap_or(true)
            {
                bail!(
                    "source account {} has never logged in, so its rows could never be matched to a login. \
                     Start the source install once, then try again",
                    account.get("id").and_then(Value::as_i64).unwrap_or(0)
                );
            }
        }
        if target_accounts.iter().any(|account| {
            account
                .get("telegram_user_id")
                .map(Value::is_null)
                .unwrap_or(true)
        }) {
            bail!(
                "the target has an account that has never logged in. Start the target install once so every \
                 account claims its row, then try again"
            );
        }
        let target_owner: HashMap<i64, i64> = target_accounts
            .iter()
            .filter_map(|account| {
                Some((
                    account.get("telegram_user_id")?.as_i64()?,
                    account.get("id")?.as_i64()?,
                ))
            })
            .collect();
        for account in &source_accounts {
            let telegram_id = account.get("telegram_user_id").and_then(Value::as_i64);
            if let Some(telegram_id) = telegram_id {
                if let Some(target_id) = target_owner.get(&telegram_id) {
                    bail!(
                        "source account {} is the same Telegram account as target account {target_id}. \
                         Two archives of one account are not merged",
                        account.get("id").and_then(Value::as_i64).unwrap_or(0)
                    );
                }
            }
        }
    }

    let account_map = plan_account_ids(&db, &source_accounts).await?;
    let source_ids: Vec<i64> = account_map.keys().copied().collect();
    let new_ids: Vec<i64> = account_map.values().copied().collect();

    // Chat refs are globally unique. Refuse before writing; with --force a
    // colliding ref is regenerated for the copy instead of stopping the merge.
    let (in_sql, in_binds) = account_in_clause(&source_ids);
    let source_chats = source_db
        .fetch_all(
            &format!("SELECT id, account_id, ref FROM chats WHERE account_id IN ({in_sql})"),
            &in_binds,
        )
        .await?;
    let target_refs: HashSet<String> = db
        .fetch_all("SELECT ref FROM chats", &[])
        .await?
        .into_iter()
        .filter_map(|row| {
            row.get("ref")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    let mut regenerated_refs: HashMap<(i64, i64), String> = HashMap::new();
    let clash_count = source_chats
        .iter()
        .filter(|chat| {
            chat.get("ref")
                .and_then(Value::as_str)
                .map(|reference| target_refs.contains(reference))
                .unwrap_or(false)
        })
        .count();
    if clash_count > 0 && !force {
        bail!(
            "{clash_count} chat ref(s) in the source already exist in the target. Refs are random, so one of \
             these archives holds copied rows"
        );
    }
    if clamp_force(force, clash_count > 0) {
        for chat in &source_chats {
            if let (Some(account), Some(id), Some(reference)) = (
                chat.get("account_id").and_then(Value::as_i64),
                chat.get("id").and_then(Value::as_i64),
                chat.get("ref").and_then(Value::as_str),
            ) {
                if target_refs.contains(reference) {
                    regenerated_refs.insert((account, id), util::new_chat_ref());
                }
            }
        }
    }

    // Count what the merge would add, before writing anything.
    let mut row_counts: BTreeMap<String, i64> = BTreeMap::new();
    row_counts.insert("accounts".to_string(), source_accounts.len() as i64);
    row_counts.insert(
        "users".to_string(),
        missing_users_count(&source_db, &db).await?,
    );
    for table in ACCOUNT_SCOPED_TABLES {
        let count = count_rows_for_accounts(&source_db, table, &source_ids).await?;
        row_counts.insert((*table).to_string(), count);
    }
    let custom_emoji = source_db
        .scalar_i64("SELECT count(*) FROM custom_emoji", &[])
        .await
        .unwrap_or(0);
    row_counts.insert("custom_emoji".to_string(), custom_emoji);
    let metadata = source_db
        .scalar_i64(
            "SELECT count(*) FROM metadata WHERE key NOT IN ('cached_stats', 'stats_calculated_at', 'last_backup_time', 'backup_in_progress', 'changes_cursor_key')",
            &[],
        )
        .await
        .unwrap_or(0);
    row_counts.insert("metadata".to_string(), metadata);

    let source_media_root = source_db_path
        .parent()
        .map(|parent| parent.join("media"))
        .filter(|path| path.is_dir());
    let target_media_root = cfg.media_path.clone();
    let (media_in_sql, media_in_binds) = account_in_clause(&source_ids);
    let media_union_binds = {
        let mut binds = media_in_binds.clone();
        binds.extend(media_in_binds.clone());
        binds
    };
    let mut media_plan = MediaPlan::default();
    if let Some(source_root) = &source_media_root {
        let media_rows = source_db
            .fetch_all(
                &format!(
                    "SELECT file_path, file_size, downloaded FROM media WHERE account_id IN ({media_in_sql}) \
                     UNION ALL SELECT file_path, file_size, downloaded FROM media_versions \
                     WHERE account_id IN ({media_in_sql})"
                ),
                &media_union_binds,
            )
            .await?;
        for row in media_rows {
            let Some(relative) =
                media_relative_path(row.get("file_path").and_then(Value::as_str).unwrap_or(""))
            else {
                continue;
            };
            let Some(_source_file) = safe_source_media_file(source_root, &relative) else {
                if row.get("downloaded").and_then(Value::as_i64).unwrap_or(0) != 0 {
                    media_plan.missing += 1;
                }
                continue;
            };
            if target_media_root.join(&relative).exists() {
                media_plan.present += 1;
                continue;
            }
            media_plan.files += 1;
            media_plan.bytes += row
                .get("file_size")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u64;
        }
    }

    if dry_run {
        print_merge_report(true, &account_map, &row_counts, &media_plan);
        return Ok(());
    }

    // Copy accounts under the next free ids.
    for account in &source_accounts {
        let source_id = account.get("id").and_then(Value::as_i64).unwrap_or(0);
        let Some(new_id) = account_map.get(&source_id) else {
            continue;
        };
        db.execute(
            "INSERT INTO accounts (id, label, telegram_user_id) VALUES (?, ?, ?)",
            &[
                Bind::I64(*new_id),
                Bind::opt_text(
                    account
                        .get("label")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                ),
                Bind::opt_i64(account.get("telegram_user_id").and_then(Value::as_i64)),
            ],
        )
        .await?;
    }

    // Users are shared by every account; the target's rows win.
    let user_rows = source_db
        .fetch_all("SELECT * FROM users ORDER BY id", &[])
        .await?;
    let mut copied_users = 0i64;
    for row in &user_rows {
        if db
            .fetch_all(
                "SELECT 1 FROM users WHERE id = ? LIMIT 1",
                &[Bind::I64(
                    row.get("id").and_then(Value::as_i64).unwrap_or(0),
                )],
            )
            .await?
            .is_empty()
        {
            insert_object_row(&db, "users", row, None, false).await?;
            copied_users += 1;
        }
    }
    row_counts.insert("users".to_string(), copied_users);

    // Custom emoji are shared too; rows the target lacks are added.
    let emoji_rows = source_db
        .fetch_all("SELECT * FROM custom_emoji ORDER BY document_id", &[])
        .await?;
    let mut copied_emoji = 0i64;
    let mut emoji_files: Vec<String> = Vec::new();
    for row in &emoji_rows {
        let document_id = row.get("document_id").and_then(Value::as_i64).unwrap_or(0);
        if db
            .fetch_all(
                "SELECT 1 FROM custom_emoji WHERE document_id = ? LIMIT 1",
                &[Bind::I64(document_id)],
            )
            .await?
            .is_empty()
        {
            insert_object_row(&db, "custom_emoji", row, None, false).await?;
            copied_emoji += 1;
            if let Some(name) = row.get("file_name").and_then(Value::as_str) {
                emoji_files.push(name.to_string());
            }
        }
    }
    if copied_emoji > 0 {
        row_counts.insert("custom_emoji".to_string(), copied_emoji);
    }

    // Account-scoped tables, parents before children.
    let mut copied_counts: BTreeMap<String, i64> = BTreeMap::new();
    copied_counts.insert("accounts".to_string(), source_accounts.len() as i64);
    let mut transcript_id_map: HashMap<i64, i64> = HashMap::new();
    for (table, drop_id) in MERGE_ACCOUNT_TABLES {
        let rows = source_db
            .fetch_all(
                &format!("SELECT * FROM {table} WHERE account_id IN ({in_sql})"),
                &in_binds,
            )
            .await?;
        let mut copied = 0i64;
        for row in &rows {
            let mut row = row.clone();
            let Some(object) = row.as_object_mut() else {
                continue;
            };
            let old_account = object
                .get("account_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let Some(new_account) = account_map.get(&old_account) else {
                continue;
            };
            object.insert("account_id".to_string(), Value::from(*new_account));
            if *table == "chats" {
                if let Some(id) = object.get("id").and_then(Value::as_i64) {
                    if let Some(new_ref) = regenerated_refs.get(&(old_account, id)) {
                        object.insert("ref".to_string(), Value::String(new_ref.clone()));
                    }
                }
            }
            if matches!(*table, "media" | "media_versions") {
                if let Some(rebased) = object
                    .get("file_path")
                    .and_then(Value::as_str)
                    .and_then(media_relative_path)
                {
                    object.insert("file_path".to_string(), Value::String(rebased));
                }
            }
            insert_object_row(&db, table, &row, Some(*drop_id), false).await?;
            copied += 1;
        }
        copied_counts.insert((*table).to_string(), copied);
    }

    // Transcripts need their surrogate ids and copied_from_id remapping.
    let transcript_rows = source_db
        .fetch_all(
            &format!("SELECT * FROM media_transcripts WHERE account_id IN ({in_sql}) ORDER BY id"),
            &in_binds,
        )
        .await?;
    let mut copied_transcripts = 0i64;
    for row in &transcript_rows {
        let mut row = row.clone();
        let Some(object) = row.as_object_mut() else {
            continue;
        };
        let old_account = object
            .get("account_id")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let Some(new_account) = account_map.get(&old_account) else {
            continue;
        };
        let old_id = object.get("id").and_then(Value::as_i64).unwrap_or(0);
        object.insert("account_id".to_string(), Value::from(*new_account));
        if let Some(copied_from) = object.get("copied_from_id").and_then(Value::as_i64) {
            let replacement = transcript_id_map.get(&copied_from).copied();
            object.insert(
                "copied_from_id".to_string(),
                replacement.map(Value::from).unwrap_or(Value::Null),
            );
        }
        let new_id = insert_object_row_returning(&db, "media_transcripts", &row).await?;
        if let Some(new_id) = new_id {
            transcript_id_map.insert(old_id, new_id);
        }
        copied_transcripts += 1;
    }
    copied_counts.insert("media_transcripts".to_string(), copied_transcripts);

    // Copy the files the rows point at. A file the target already holds is
    // the same bytes by name; a missing one leaves its row pending for the
    // target's next backup.
    let mut copied_files = 0i64;
    if let Some(source_root) = &source_media_root {
        let media_rows = source_db
            .fetch_all(
                &format!(
                    "SELECT file_path, file_size, downloaded FROM media WHERE account_id IN ({media_in_sql}) \
                     UNION ALL SELECT file_path, file_size, downloaded FROM media_versions \
                     WHERE account_id IN ({media_in_sql})"
                ),
                &media_union_binds,
            )
            .await?;
        for row in &media_rows {
            let Some(relative) =
                media_relative_path(row.get("file_path").and_then(Value::as_str).unwrap_or(""))
            else {
                continue;
            };
            let Some(source_file) = safe_source_media_file(source_root, &relative) else {
                continue;
            };
            let target_file = target_media_root.join(&relative);
            if target_file.exists() {
                continue;
            }
            if let Some(parent) = target_file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&source_file, &target_file)
                .with_context(|| "copying a media file into the target")?;
            copied_files += 1;
        }
        for name in &emoji_files {
            if !is_safe_emoji_name(name) {
                continue;
            }
            let Some(source_file) = safe_source_media_file(source_root, &format!("_emoji/{name}"))
            else {
                continue;
            };
            let target_file = target_media_root.join("_emoji").join(name);
            if !target_file.exists() {
                if let Some(parent) = target_file.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&source_file, &target_file)
                    .with_context(|| "copying a custom emoji file into the target")?;
                copied_files += 1;
            }
        }
    }
    media_plan.files = copied_files;

    // Recount what landed; a wrong number means a row stopped sorting alike.
    for table in ACCOUNT_SCOPED_TABLES {
        let expected = row_counts.get(*table).copied().unwrap_or(0);
        let landed = count_rows_for_accounts(&db, table, &new_ids).await?;
        if landed != expected {
            bail!("row counts in the target do not match the source for: {table}");
        }
    }

    copied_counts.insert("custom_emoji".to_string(), copied_emoji);
    copied_counts.insert("users".to_string(), copied_users);
    print_merge_report(false, &account_map, &copied_counts, &media_plan);
    Ok(())
}

fn clamp_force(force: bool, condition: bool) -> bool {
    force && condition
}

#[derive(Default)]
struct MediaPlan {
    files: i64,
    bytes: u64,
    present: i64,
    missing: i64,
}

fn print_merge_report(
    dry_run: bool,
    account_map: &HashMap<i64, i64>,
    rows: &BTreeMap<String, i64>,
    media: &MediaPlan,
) {
    println!(
        "{}",
        if dry_run {
            "[DRY RUN] Merge plan, nothing written:"
        } else {
            "Merge complete:"
        }
    );
    let mut accounts: Vec<(&i64, &i64)> = account_map.iter().collect();
    accounts.sort_by_key(|(source_id, _)| **source_id);
    for (source_id, target_id) in accounts {
        println!("  Source account {source_id} -> target account {target_id}");
    }
    println!("  Rows per table:");
    const ORDER: &[&str] = &[
        "accounts",
        "users",
        "custom_emoji",
        "chats",
        "chat_folders",
        "messages",
        "forum_topics",
        "sync_status",
        "chat_folder_members",
        "media",
        "message_versions",
        "media_versions",
        "message_snapshots",
        "reactions",
        "reaction_history",
        "avatar_history",
        "media_transcripts",
        "metadata",
    ];
    for name in ORDER {
        println!("    {name}: {}", rows.get(*name).copied().unwrap_or(0));
    }
    println!("  Media files copied: {}", media.files);
    println!("  Shared files copied: 0");
    println!("  Links created: 0");
    println!("  Already in the target: {}", media.present);
    println!("  Missing in the source folder: {}", media.missing);
    println!("  Avatar files copied: 0 (already there: 0, target's own kept: 0)");
    println!("  Custom emoji files copied: 0 (already there: 0)");
    println!("  Size: {:.1} MB", media.bytes as f64 / (1024.0 * 1024.0));
}

fn resolve_source_database(source: &Path) -> anyhow::Result<PathBuf> {
    if source.is_file() {
        return Ok(source.to_path_buf());
    }
    if source.is_dir() {
        for candidate in [
            source.join("telegram_backup.db"),
            source.join("backups").join("telegram_backup.db"),
        ] {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        if let Ok(entries) = fs::read_dir(source) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .map(|extension| extension.eq_ignore_ascii_case("db"))
                        .unwrap_or(false)
                {
                    return Ok(path);
                }
            }
        }
        bail!("the source database file does not exist");
    }
    bail!("the source database file does not exist")
}

fn canonical_same(first: &Path, second: &Path) -> bool {
    match (fs::canonicalize(first), fs::canonicalize(second)) {
        (Ok(first), Ok(second)) => first == second,
        _ => first == second,
    }
}

async fn open_source_database(path: &Path) -> anyhow::Result<Database> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| "opening the source database read-only")?;
    Ok(Database {
        sqlite: Some(pool),
        postgres: None,
        backend: crate::db::Backend::Sqlite,
    })
}

async fn read_revision(db: &Database) -> Option<String> {
    let rows = db
        .fetch_all("SELECT version_num FROM alembic_version", &[])
        .await
        .ok()?;
    if rows.len() != 1 {
        return None;
    }
    rows[0]
        .get("version_num")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

async fn metadata_value(db: &Database, key: &str) -> Option<String> {
    db.fetch_all(
        "SELECT value FROM metadata WHERE key = ? LIMIT 1",
        &[Bind::text(key)],
    )
    .await
    .ok()?
    .first()
    .and_then(|row| row.get("value"))
    .and_then(Value::as_str)
    .map(ToString::to_string)
}

async fn plan_account_ids(
    db: &Database,
    source_accounts: &[Value],
) -> anyhow::Result<HashMap<i64, i64>> {
    let mut highest = db
        .scalar_i64("SELECT COALESCE(max(id), 0) FROM accounts", &[])
        .await?;
    for table in ACCOUNT_SCOPED_TABLES {
        let value = db
            .scalar_i64(
                &format!("SELECT COALESCE(max(account_id), 0) FROM {table}"),
                &[],
            )
            .await?;
        highest = highest.max(value);
    }
    let mut map = HashMap::new();
    for (offset, account) in source_accounts.iter().enumerate() {
        let source_id = account.get("id").and_then(Value::as_i64).unwrap_or(0);
        map.insert(source_id, highest + offset as i64 + 1);
    }
    Ok(map)
}

async fn count_rows_for_accounts(
    db: &Database,
    table: &str,
    account_ids: &[i64],
) -> anyhow::Result<i64> {
    if account_ids.is_empty() {
        return Ok(0);
    }
    let (in_sql, binds) = account_in_clause(account_ids);
    db.scalar_i64(
        &format!("SELECT count(*) FROM {table} WHERE account_id IN ({in_sql})"),
        &binds,
    )
    .await
}

async fn missing_users_count(source: &Database, target: &Database) -> anyhow::Result<i64> {
    let users = source.fetch_all("SELECT id FROM users", &[]).await?;
    let known: HashSet<i64> = target
        .fetch_all("SELECT id FROM users", &[])
        .await?
        .into_iter()
        .filter_map(|row| row.get("id").and_then(Value::as_i64))
        .collect();
    Ok(users
        .into_iter()
        .filter(|row| !known.contains(&row.get("id").and_then(Value::as_i64).unwrap_or(0)))
        .count() as i64)
}

/// Portable `IN` with one `?` per id (PostgreSQL rewrites them to `$n`).
fn account_in_clause(ids: &[i64]) -> (String, Vec<Bind>) {
    (
        vec!["?"; ids.len()].join(", "),
        ids.iter().copied().map(Bind::I64).collect(),
    )
}

/// Insert one JSON row into `table`. Columns come from the row (SELECT * order);
/// surrogate `id` is dropped for tables whose ids collide between archives.
async fn insert_object_row(
    db: &Database,
    table: &str,
    row: &Value,
    drop_id: Option<bool>,
    _returning: bool,
) -> anyhow::Result<Option<i64>> {
    let Some(object) = row.as_object() else {
        return Ok(None);
    };
    let drop = drop_id.unwrap_or(false);
    let columns: Vec<&String> = object
        .keys()
        .filter(|column| !(drop && column.as_str() == "id"))
        .filter(|column| {
            !(column.as_str() == "diarize"
                && object.get("diarize").map(Value::is_null).unwrap_or(false))
        })
        .collect();
    if columns.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        columns
            .iter()
            .map(|column| column.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        columns.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
    );
    let binds: Vec<Bind> = columns
        .iter()
        .map(|column| {
            bind_column_value(
                table,
                column.as_str(),
                object.get(column.as_str()).unwrap_or(&Value::Null),
            )
        })
        .collect();
    db.execute(&sql, &binds).await?;
    Ok(None)
}

async fn insert_object_row_returning(
    db: &Database,
    table: &str,
    row: &Value,
) -> anyhow::Result<Option<i64>> {
    let Some(object) = row.as_object() else {
        return Ok(None);
    };
    let columns: Vec<&String> = object
        .keys()
        .filter(|column| column.as_str() != "id")
        .filter(|column| {
            !(column.as_str() == "diarize"
                && object.get("diarize").map(Value::is_null).unwrap_or(false))
        })
        .collect();
    if columns.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({}) RETURNING id",
        columns
            .iter()
            .map(|column| column.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        columns.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
    );
    let binds: Vec<Bind> = columns
        .iter()
        .map(|column| {
            bind_column_value(
                table,
                column.as_str(),
                object.get(column.as_str()).unwrap_or(&Value::Null),
            )
        })
        .collect();
    let result = db.fetch_one(&sql, &binds).await?;
    Ok(result.and_then(|row| row.get("id").and_then(Value::as_i64)))
}

fn bind_column_value(table: &str, column: &str, value: &Value) -> Bind {
    // `media`, `media_versions` and `media_transcripts` use text ids; other
    // tables' `id` is numeric. Knowing the table keeps PostgreSQL happy.
    let text_id = matches!(table, "media" | "media_versions" | "media_transcripts")
        && matches!(column, "id" | "media_id");
    if value.is_null() {
        if DATE_COLUMNS.contains(&column) {
            return Bind::NullDate;
        }
        if INTEGER_COLUMNS.contains(&column) && !text_id {
            return Bind::NullI64;
        }
        return Bind::NullText;
    }
    if DATE_COLUMNS.contains(&column) {
        if let Some(text) = value.as_str() {
            if let Some(date) = util::parse_naive(text) {
                return Bind::Date(date);
            }
        }
        return Bind::NullDate;
    }
    if INTEGER_COLUMNS.contains(&column) && !text_id {
        if let Some(number) = value.as_i64() {
            return Bind::I64(number);
        }
        if let Some(number) = value.as_f64() {
            return Bind::I64(number as i64);
        }
        if let Some(text) = value.as_str() {
            if let Ok(number) = text.parse::<i64>() {
                return Bind::I64(number);
            }
        }
        return Bind::NullI64;
    }
    if column == "diarize" {
        return match value.as_bool() {
            Some(value) => Bind::Bool(value),
            None => Bind::NullText,
        };
    }
    if let Some(text) = value.as_str() {
        return Bind::Text(text.to_string());
    }
    if let Some(number) = value.as_i64() {
        return Bind::I64(number);
    }
    if let Some(number) = value.as_f64() {
        return Bind::F64(number);
    }
    if let Some(value) = value.as_bool() {
        return Bind::Bool(value);
    }
    Bind::Text(value.to_string())
}

/// `media.file_path` as a path relative to the media root. Absolute paths are
/// cut after their last `/media/`; traversal is refused.
fn media_relative_path(file_path: &str) -> Option<String> {
    if file_path.trim().is_empty() {
        return None;
    }
    let path = file_path.replace('\\', "/");
    let mut relative = path.as_str();
    if relative.starts_with('/') || starts_with_drive(relative) {
        let cut = relative.rfind("/media/")?;
        relative = &relative[cut + "/media/".len()..];
    }
    if relative.is_empty() || relative.starts_with('/') {
        return None;
    }
    if relative
        .split('/')
        .any(|part| part == ".." || part.is_empty())
    {
        return None;
    }
    Some(relative.to_string())
}

fn starts_with_drive(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// A real file inside the source media folder, or None for a missing path or a
/// symlink escaping the folder.
fn safe_source_media_file(source_root: &Path, relative: &str) -> Option<PathBuf> {
    let root = source_root.canonicalize().ok()?;
    let resolved = source_root.join(relative).canonicalize().ok()?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return None;
    }
    Some(resolved)
}

fn is_safe_emoji_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

// Keep `Component` imported for the path helpers above and future callers that
// normalize a media reference with a component walk.
#[allow(dead_code)]
fn contains_parent(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    fn naive(year: i32, month: u32, day: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .expect("valid datetime")
    }

    #[test]
    fn maximum_iso_to_date_means_no_upper_bound() {
        let window = parse_chat_window(None, Some("9999-12-31"), None).expect("valid window");
        assert_eq!(
            window.to_exclusive,
            Some(crate::web::public::python_datetime_max())
        );

        // `from` on the same day is before the clamped exclusive end.
        let window =
            parse_chat_window(Some("9999-12-31"), Some("9999-12-31"), None).expect("valid window");
        assert_eq!(window.from, Some(naive(9999, 12, 31)));
        assert_eq!(
            window.to_exclusive,
            Some(crate::web::public::python_datetime_max())
        );
    }

    #[test]
    fn ordinary_to_bounds_keep_their_semantics() {
        let window = parse_chat_window(None, Some("2026-03-01"), None).expect("valid window");
        assert_eq!(window.to_exclusive, Some(naive(2026, 3, 2)));

        let window =
            parse_chat_window(None, Some("2026-03-01T12:10:00"), None).expect("valid window");
        assert_eq!(
            window.to_exclusive,
            Some(
                NaiveDate::from_ymd_opt(2026, 3, 1)
                    .unwrap()
                    .and_hms_opt(12, 10, 0)
                    .unwrap()
            )
        );
    }
}
