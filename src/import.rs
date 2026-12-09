//! Import Telegram Desktop exports (JSON stream and HTML chat folders).
//!
//! Two input shapes are accepted, matching `telegram_archive/telegram_import.py`:
//!
//! * `result.json` — a full-account export (`chats.list[].messages`) or a
//!   single-chat export (top-level `messages`).
//! * `messages.html` (+ `messages2.html`, ...) — a per-chat HTML export.
//!
//! Everything lands in the same schema the backup writes, under account 1
//! (the migration-seeded row). Every write is an idempotent upsert, so
//! `--merge` can replay a chat into rows the archiver already captured.

use anyhow::{Context, anyhow, bail};
use chrono::{NaiveDateTime, TimeZone, Utc};
use scraper::{ElementRef, Html, Selector};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::config::Config;
use crate::db::{Bind, Database};
use crate::util;

type CliResult = crate::error::Result<()>;

const ACCOUNT_ID: i64 = 1;
const WHOLE_FILE_LIMIT: u64 = 256 * 1024 * 1024;

const CHAT_TYPE_MAP: &[(&str, &str)] = &[
    ("personal_chat", "private"),
    ("bot_chat", "private"),
    ("saved_messages", "private"),
    ("private_group", "group"),
    ("private_supergroup", "supergroup"),
    ("public_supergroup", "supergroup"),
    ("private_channel", "channel"),
    ("public_channel", "channel"),
];

const MEDIA_TYPE_MAP: &[(&str, &str)] = &[
    ("animation", "animation"),
    ("video_file", "video"),
    ("video_message", "video_note"),
    ("voice_message", "voice"),
    ("audio_file", "audio"),
    ("sticker", "sticker"),
];

struct ImportSummary {
    chats_imported: usize,
    total_messages: usize,
    total_media: usize,
    details: Vec<ImportDetail>,
}

struct ImportDetail {
    chat_id: i64,
    chat_name: String,
    messages: usize,
    media: usize,
}

pub async fn run_import(
    cfg: Config,
    path: PathBuf,
    chat_id: Option<i64>,
    dry_run: bool,
    skip_media: bool,
    merge: bool,
) -> CliResult {
    match import_inner(&cfg, &path, chat_id, dry_run, skip_media, merge).await {
        Ok(summary) => {
            println!();
            println!(
                "{}Import complete:",
                if dry_run { "[DRY RUN] " } else { "" }
            );
            println!("  Chats: {}", summary.chats_imported);
            println!("  Messages: {}", summary.total_messages);
            println!("  Media files: {}", summary.total_media);
            for detail in &summary.details {
                println!(
                    "  - {} (ID {}): {} messages, {} media",
                    detail.chat_name, detail.chat_id, detail.messages, detail.media
                );
            }
            Ok(())
        }
        Err(error) => {
            eprintln!("Import failed: {error}");
            std::process::exit(1);
        }
    }
}

async fn import_inner(
    cfg: &Config,
    path: &Path,
    chat_id: Option<i64>,
    dry_run: bool,
    skip_media: bool,
    merge: bool,
) -> anyhow::Result<ImportSummary> {
    let root = if path.is_file() {
        path.parent().unwrap_or(Path::new("."))
    } else {
        path
    };
    let root = if root.exists() {
        root.canonicalize()
            .with_context(|| format!("opening the export folder {}", root.display()))?
    } else {
        // Python's `Path.resolve()` does not require the folder to exist; the
        // "no result.json or messages.html" message below then names the
        // absolute path the user gave.
        std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf())
    };

    let result_file = resolve_control_file(&root, "result.json");
    let html_files = find_html_files(&root);

    let db = Database::connect().await?;
    db.init_schema().await?;

    let mut summary = ImportSummary {
        chats_imported: 0,
        total_messages: 0,
        total_media: 0,
        details: Vec::new(),
    };

    if let Some(result_file) = result_file {
        tracing::info!(target: "telegram_archive::telegram_import", "Reading {}...", result_file.display());
        import_json_export(
            cfg,
            &db,
            &root,
            &result_file,
            chat_id,
            dry_run,
            skip_media,
            merge,
            &mut summary,
        )
        .await?;
    } else if !html_files.is_empty() {
        tracing::info!(target: "telegram_archive::telegram_import", "Detected HTML export format ({} file(s))", html_files.len());
        let Some(chat_id) = chat_id.filter(|id| *id != 0) else {
            db.close().await;
            bail!(
                "HTML exports (per-chat) don't include a chat ID. Please provide --chat-id (-c) with the Telegram chat ID \
                 (e.g., -c 123456789 for a private chat, -c -1001234567890 for a supergroup)."
            );
        };
        let (chat_name, messages) = parse_html_export(&html_files)?;
        let meta = Value::Object({
            let mut map = Map::new();
            map.insert("name".to_string(), Value::String(chat_name.clone()));
            map.insert("type".to_string(), Value::String("html_export".to_string()));
            map.insert("id".to_string(), Value::from(0));
            map
        });
        let detail = import_chat(
            cfg,
            &db,
            &root,
            &meta,
            &messages,
            chat_id,
            "html_export",
            Some(messages.len()),
            dry_run,
            skip_media,
            merge,
            None,
        )
        .await?;
        summary.chats_imported += 1;
        summary.total_messages += detail.messages;
        summary.total_media += detail.media;
        summary.details.push(detail);
    } else {
        db.close().await;
        bail!(
            "No result.json or messages.html found in {}. Expected a Telegram Desktop export directory.",
            root.display()
        );
    }

    db.close().await;
    Ok(summary)
}

// ---------------------------------------------------------------------------
// JSON export
// ---------------------------------------------------------------------------

async fn import_json_export(
    cfg: &Config,
    db: &Database,
    root: &Path,
    result_file: &Path,
    chat_id_override: Option<i64>,
    dry_run: bool,
    skip_media: bool,
    merge: bool,
    summary: &mut ImportSummary,
) -> anyhow::Result<()> {
    let size = fs::metadata(result_file)?.len();
    if size <= WHOLE_FILE_LIMIT {
        let data = fs::read(result_file)?;
        let document: Value =
            serde_json::from_slice(&data).with_context(|| "reading result.json as JSON")?;
        let owner = document
            .get("personal_information")
            .and_then(|info| info.get("user_id"))
            .and_then(value_i64);

        if let Some(messages) = document.get("messages").and_then(Value::as_array) {
            // Single-chat export: top-level scalars are the chat's metadata.
            let derived = derive_chat_id(
                document.get("id").and_then(value_i64).unwrap_or(0),
                document
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("personal_chat"),
            );
            let selected = chat_id_override.unwrap_or(derived);
            if selected == 0 {
                bail!("No chats found in export file");
            }
            report_chat(
                cfg,
                db,
                root,
                &document,
                messages,
                selected,
                document
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("personal_chat"),
                dry_run,
                skip_media,
                merge,
                owner,
                summary,
            )
            .await?;
            return Ok(());
        }

        let chats = document
            .get("chats")
            .and_then(|chats| chats.get("list"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if chats.is_empty() {
            bail!("No chats found in export file");
        }
        for chat in &chats {
            let meta = chat;
            let messages = chat
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let export_type = meta
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("personal_chat");
            let derived =
                derive_chat_id(meta.get("id").and_then(value_i64).unwrap_or(0), export_type);
            let selected = chat_id_override.unwrap_or(derived);
            if selected == 0 {
                tracing::warn!("Skipping a chat entry with no ID");
                if chat_id_override.is_some() {
                    break;
                }
                continue;
            }
            report_chat(
                cfg,
                db,
                root,
                meta,
                messages,
                selected,
                export_type,
                dry_run,
                skip_media,
                merge,
                owner,
                summary,
            )
            .await?;
            if chat_id_override.is_some() {
                tracing::info!(
                    "--chat-id provided with multi-chat export; only importing first chat"
                );
                break;
            }
        }
        return Ok(());
    }

    // Very large full-account exports: locate `personal_information` and walk
    // the chats list one object at a time instead of materializing the root.
    let data = fs::read(result_file)?;
    let root_span = json_root_span(&data)?;
    let owner = object_field_span(&data, root_span.0, root_span.1, "personal_information")
        .and_then(|span| serde_json::from_slice::<Value>(&data[span.0..span.1]).ok())
        .and_then(|info| info.get("user_id").and_then(value_i64));
    let chats_span = object_field_span(&data, root_span.0, root_span.1, "chats")
        .ok_or_else(|| anyhow!("No chats found in export file"))?;
    let chats_object = json_value_span(&data, chats_span.0, chats_span.1)?;
    let list_span = object_field_span(&data, chats_object.0, chats_object.1, "list")
        .ok_or_else(|| anyhow!("No chats found in export file"))?;
    let items = array_item_spans(&data, list_span.0, list_span.1)?;
    let mut seen_any = false;
    for (start, end) in items {
        let chat: Value = serde_json::from_slice(&data[start..end])
            .with_context(|| "reading one chat from result.json")?;
        seen_any = true;
        let export_type = chat
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("personal_chat");
        let derived = derive_chat_id(chat.get("id").and_then(value_i64).unwrap_or(0), export_type);
        let selected = chat_id_override.unwrap_or(derived);
        if selected == 0 {
            tracing::warn!("Skipping a chat entry with no ID");
            continue;
        }
        let messages = chat
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        report_chat(
            cfg,
            db,
            root,
            &chat,
            messages,
            selected,
            export_type,
            dry_run,
            skip_media,
            merge,
            owner,
            summary,
        )
        .await?;
        if chat_id_override.is_some() {
            break;
        }
    }
    if !seen_any {
        bail!("No chats found in export file");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn report_chat(
    cfg: &Config,
    db: &Database,
    root: &Path,
    meta: &Value,
    messages: &[Value],
    chat_id: i64,
    export_type: &str,
    dry_run: bool,
    skip_media: bool,
    merge: bool,
    owner: Option<i64>,
    summary: &mut ImportSummary,
) -> anyhow::Result<()> {
    let detail = import_chat(
        cfg,
        db,
        root,
        meta,
        messages,
        chat_id,
        export_type,
        None,
        dry_run,
        skip_media,
        merge,
        owner,
    )
    .await?;
    summary.chats_imported += 1;
    summary.total_messages += detail.messages;
    summary.total_media += detail.media;
    summary.details.push(detail);
    Ok(())
}

// ---------------------------------------------------------------------------
// One chat
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn import_chat(
    cfg: &Config,
    db: &Database,
    export_root: &Path,
    meta: &Value,
    messages: &[Value],
    chat_id: i64,
    export_type: &str,
    total: Option<usize>,
    dry_run: bool,
    skip_media: bool,
    merge: bool,
    owner_user_id: Option<i64>,
) -> anyhow::Result<ImportDetail> {
    let chat_name = meta
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| meta.get("title").and_then(Value::as_str))
        .unwrap_or("Unknown")
        .to_string();
    match total {
        Some(total) => tracing::info!(
            target: "telegram_archive::telegram_import",
            "Importing chat (type: {export_type}) - {total} messages"
        ),
        None => tracing::info!(
            target: "telegram_archive::telegram_import",
            "Importing chat (type: {export_type})"
        ),
    }

    if !merge {
        let existing = db
            .scalar_i64(
                "SELECT count(*) FROM messages WHERE account_id = ? AND chat_id = ?",
                &[Bind::I64(ACCOUNT_ID), Bind::I64(chat_id)],
            )
            .await?;
        if existing > 0 {
            bail!(
                "Chat {chat_id} ('{chat_name}') already has {existing} messages. Use --merge to import into an existing chat."
            );
        }
    }

    let existing_chat = db
        .fetch_one(
            "SELECT title, first_name, last_name FROM chats WHERE account_id = ? AND id = ?",
            &[Bind::I64(ACCOUNT_ID), Bind::I64(chat_id)],
        )
        .await?;
    let fill_name = !has_archived_name(
        existing_chat.as_ref(),
        &["title", "first_name", "last_name"],
    );
    let archived_type = if export_type == "html_export" {
        None
    } else if matches!(export_type, "personal_chat" | "bot_chat") {
        Some("private".to_string())
    } else {
        Some(
            CHAT_TYPE_MAP
                .iter()
                .find(|entry| entry.0 == export_type)
                .map(|entry| entry.1.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        )
    };

    let mut chat_fields: Vec<(&str, Bind)> = Vec::new();
    if let Some(archived_type) = &archived_type {
        chat_fields.push(("type", Bind::text(archived_type.clone())));
    }
    if export_type == "html_export" {
        if existing_chat.is_none() {
            chat_fields.push(("title", Bind::text(chat_name.clone())));
        }
    } else if matches!(export_type, "personal_chat" | "bot_chat") {
        if fill_name {
            chat_fields.push(("first_name", Bind::text(chat_name.clone())));
        }
    } else if !chat_name.trim().is_empty() || fill_name {
        chat_fields.push(("title", Bind::text(chat_name.clone())));
    }

    if !dry_run {
        if existing_chat.is_none() {
            if !chat_fields.iter().any(|(column, _)| *column == "type") {
                chat_fields.push(("type", Bind::text("unknown")));
            }
            let mut columns = vec!["account_id", "id", "ref"];
            let mut binds = vec![
                Bind::I64(ACCOUNT_ID),
                Bind::I64(chat_id),
                Bind::text(util::new_chat_ref()),
            ];
            for (column, bind) in &chat_fields {
                columns.push(*column);
                binds.push(bind.clone());
            }
            columns.push("last_synced_message_id");
            binds.push(Bind::I64(0));
            columns.push("created_at");
            binds.push(Bind::Date(util::now_naive()));
            columns.push("updated_at");
            binds.push(Bind::Date(util::now_naive()));
            let sql = format!(
                "INSERT INTO chats ({}) VALUES ({})",
                columns.join(", "),
                vec!["?"; columns.len()].join(", ")
            );
            db.execute(&sql, &binds).await?;
        } else if !chat_fields.is_empty() {
            let mut sql = String::from("UPDATE chats SET ");
            let mut binds = Vec::new();
            for (index, (column, bind)) in chat_fields.iter().enumerate() {
                if index > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(column);
                sql.push_str(" = ?");
                binds.push(bind.clone());
            }
            sql.push_str(", updated_at = ? WHERE account_id = ? AND id = ?");
            binds.push(Bind::Date(util::now_naive()));
            binds.push(Bind::I64(ACCOUNT_ID));
            binds.push(Bind::I64(chat_id));
            db.execute(&sql, &binds).await?;
        }
    }

    let mut seen_users: HashSet<i64> = HashSet::new();
    let mut msg_count = 0usize;
    let mut media_count = 0usize;
    let mut max_msg_id: i64 = 0;
    let mut min_msg_id: i64 = 0;

    for msg in messages {
        let Some(msg_id) = msg.get("id").and_then(value_i64) else {
            continue;
        };
        let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("message");

        let (sender_name, sender_id) = if msg_type == "service" {
            (
                clean_sender_name(msg.get("actor")).or_else(|| clean_sender_name(msg.get("from"))),
                parse_from_id(
                    msg.get("actor_id")
                        .or_else(|| msg.get("from_id"))
                        .and_then(Value::as_str),
                ),
            )
        } else {
            (
                clean_sender_name(msg.get("from")),
                parse_from_id(msg.get("from_id").and_then(Value::as_str)),
            )
        };

        if !dry_run {
            if let Some(sender_id) = sender_id.filter(|id| *id > 0) {
                if seen_users.insert(sender_id) {
                    let existing_user = db
                        .fetch_one(
                            "SELECT first_name, last_name FROM users WHERE id = ?",
                            &[Bind::I64(sender_id)],
                        )
                        .await?;
                    match existing_user {
                        None => {
                            db.execute(
                                "INSERT INTO users (id, first_name, is_bot, created_at, updated_at) \
                                 VALUES (?, ?, 0, ?, ?)",
                                &[
                                    Bind::I64(sender_id),
                                    Bind::text(sender_name.clone().unwrap_or_default()),
                                    Bind::Date(util::now_naive()),
                                    Bind::Date(util::now_naive()),
                                ],
                            )
                            .await?;
                        }
                        Some(user)
                            if sender_name.is_some()
                                && !has_archived_name(
                                    Some(&user),
                                    &["first_name", "last_name"],
                                ) =>
                        {
                            db.execute(
                                "UPDATE users SET first_name = ?, updated_at = ? WHERE id = ?",
                                &[
                                    Bind::text(sender_name.clone().unwrap_or_default()),
                                    Bind::Date(util::now_naive()),
                                    Bind::I64(sender_id),
                                ],
                            )
                            .await?;
                        }
                        Some(_) => {}
                    }
                }
            }
        }

        let text = if msg_type == "service" {
            build_service_text(msg)
        } else {
            flatten_text(msg.get("text"))
        };
        let Some(date) = parse_date(msg) else {
            tracing::warn!("Skipping message {msg_id}: no valid date");
            continue;
        };
        max_msg_id = max_msg_id.max(msg_id);
        min_msg_id = if min_msg_id == 0 {
            msg_id
        } else {
            min_msg_id.min(msg_id)
        };

        let edit_date = parse_edited_date(msg);
        let mut raw = Map::new();
        if let Some(forwarded_from) = msg.get("forwarded_from").and_then(Value::as_str) {
            raw.insert(
                "forward_from_name".to_string(),
                Value::String(forwarded_from.to_string()),
            );
        }
        if msg_type != "service" {
            if let Some((key, payload)) = export_media_payload(msg, edit_date.unwrap_or(date)) {
                raw.insert(key.to_string(), payload);
            }
        }
        let raw_data = python_compact_json(&Value::Object(raw));
        let reply_to = msg.get("reply_to_message_id").and_then(value_i64);
        let reply_to_top = msg
            .get("reply_to_top_id")
            .and_then(value_i64)
            .or_else(|| msg.get("topic_id").and_then(value_i64))
            .or_else(|| msg.get("reply_to_peer_id").and_then(value_i64));
        let is_outgoing = match (owner_user_id, sender_id) {
            (Some(owner), Some(sender)) => Some(if sender == owner { 1i64 } else { 0i64 }),
            _ => None,
        };

        let mut columns: Vec<String> = vec![
            "account_id".into(),
            "id".into(),
            "chat_id".into(),
            "date".into(),
            "text".into(),
            "is_outgoing".into(),
            "is_pinned".into(),
            "is_deleted".into(),
        ];
        let mut binds: Vec<Bind> = vec![
            Bind::I64(ACCOUNT_ID),
            Bind::I64(msg_id),
            Bind::I64(chat_id),
            Bind::Date(date),
            Bind::text(text.clone()),
            Bind::I64(is_outgoing.unwrap_or(0)),
            Bind::I64(0),
            Bind::I64(0),
        ];
        macro_rules! put {
            ($name:expr, $bind:expr) => {{
                columns.push($name.to_string());
                binds.push($bind);
            }};
        }
        put!("sender_id", Bind::opt_i64(sender_id));
        put!("sender_name", Bind::opt_text(sender_name.clone()));
        put!("reply_to_msg_id", Bind::opt_i64(reply_to));
        if let Some(top) = reply_to_top {
            put!("reply_to_top_id", Bind::I64(top));
        }
        put!("edit_date", Bind::opt_date(edit_date));
        put!("raw_data", Bind::text(raw_data));

        let mut updates: Vec<String> = vec![
            "sender_id = excluded.sender_id".into(),
            "sender_name = excluded.sender_name".into(),
            "date = excluded.date".into(),
            "text = excluded.text".into(),
            "reply_to_msg_id = excluded.reply_to_msg_id".into(),
            "raw_data = excluded.raw_data".into(),
            "edit_date = excluded.edit_date".into(),
        ];
        if reply_to_top.is_some() {
            updates.push("reply_to_top_id = excluded.reply_to_top_id".into());
        }
        if is_outgoing.is_some() {
            updates.push("is_outgoing = excluded.is_outgoing".into());
        }
        let sql = format!(
            "INSERT INTO messages ({}) VALUES ({}) ON CONFLICT (account_id, chat_id, id) DO UPDATE SET {}",
            columns.join(", "),
            vec!["?"; columns.len()].join(", "),
            updates.join(", ")
        );
        if !dry_run {
            db.execute(&sql, &binds).await?;
        }
        msg_count += 1;

        if !skip_media {
            if let Some((media_type, relative, original_name)) = detect_media(msg) {
                if dry_run {
                    media_count += 1;
                } else if let Some(media) = import_media(
                    cfg,
                    db,
                    export_root,
                    &chat_id,
                    msg_id,
                    media_type,
                    &relative,
                    original_name,
                    msg,
                )
                .await?
                {
                    if media {
                        media_count += 1;
                    }
                }
            }
        }
    }

    if !dry_run && msg_count > 0 {
        if min_msg_id > 1 {
            tracing::warn!(
                "Export starts at message id {min_msg_id}, not the chat head - sweep cursor left unchanged \
                 so the next backup run can still fetch the older history"
            );
        } else {
            let current = db
                .scalar_i64(
                    "SELECT last_message_id FROM sync_status WHERE account_id = ? AND chat_id = ?",
                    &[Bind::I64(ACCOUNT_ID), Bind::I64(chat_id)],
                )
                .await
                .unwrap_or(0);
            if max_msg_id > current {
                db.execute(
                    "INSERT INTO sync_status \
                     (account_id, chat_id, last_message_id, last_sync_date, message_count) \
                     VALUES (?, ?, ?, ?, ?) \
                     ON CONFLICT (account_id, chat_id) DO UPDATE SET \
                     last_message_id = CASE WHEN sync_status.last_message_id > excluded.last_message_id \
                         THEN sync_status.last_message_id ELSE excluded.last_message_id END, \
                     last_sync_date = excluded.last_sync_date, \
                     message_count = sync_status.message_count + excluded.message_count",
                    &[
                        Bind::I64(ACCOUNT_ID),
                        Bind::I64(chat_id),
                        Bind::I64(max_msg_id),
                        Bind::Date(util::now_naive()),
                        Bind::I64(msg_count as i64),
                    ],
                )
                .await?;
            }
        }
    }

    tracing::info!(
        target: "telegram_archive::telegram_import",
        "{} {msg_count} messages and {media_count} media files",
        if dry_run { "Would import" } else { "Imported" }
    );
    Ok(ImportDetail {
        chat_id,
        chat_name,
        messages: msg_count,
        media: media_count,
    })
}

async fn import_media(
    cfg: &Config,
    db: &Database,
    export_root: &Path,
    chat_id: &i64,
    message_id: i64,
    media_type: &str,
    relative: &str,
    original_name: Option<String>,
    msg: &Value,
) -> anyhow::Result<Option<bool>> {
    let Some(source) = resolve_export_media_path(export_root, relative) else {
        tracing::warn!(
            "Skipping imported media outside the export root or missing from the export"
        );
        return Ok(None);
    };
    let file_size = match fs::metadata(&source) {
        Ok(metadata) => metadata.len(),
        Err(_) => return Ok(None),
    };
    let media_root = &cfg.media_path;
    fs::create_dir_all(media_root).ok();
    let dest_dir = media_root.join(chat_id.to_string());
    if let Err(error) = fs::create_dir_all(&dest_dir) {
        tracing::warn!(
            "Skipping imported media after an invalid path or filesystem error ({})",
            error.kind()
        );
        return Ok(None);
    }
    let Ok(canonical_root) = media_root.canonicalize() else {
        return Ok(None);
    };
    let Ok(canonical_dir) = dest_dir.canonicalize() else {
        return Ok(None);
    };
    if !canonical_dir.starts_with(&canonical_root) {
        tracing::warn!("Skipping imported media with an unsafe destination");
        return Ok(None);
    }

    let media_id = format!("import_{chat_id}_{message_id}");
    let fallback_name = Path::new(&relative.replace('\\', "/"))
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
        .to_string();
    let original_name = original_name.unwrap_or(fallback_name);
    let dest_name = util::build_media_filename(&media_id, &original_name, cfg.max_filename_bytes);
    let dest_file = dest_dir.join(&dest_name);
    if dest_file
        .symlink_metadata()
        .map(|meta| meta.is_symlink())
        .unwrap_or(false)
    {
        tracing::warn!("Skipping imported media with an unsafe destination");
        return Ok(None);
    }
    if !dest_file.exists() {
        if let Err(error) = fs::copy(&source, &dest_file) {
            tracing::warn!(
                "Skipping imported media after a filesystem error ({})",
                error.kind()
            );
            return Ok(None);
        }
    }

    let existing = db
        .scalar_i64(
            "SELECT count(*) FROM media WHERE account_id = ? AND chat_id = ? AND message_id = ? AND id <> ?",
            &[
                Bind::I64(ACCOUNT_ID),
                Bind::I64(*chat_id),
                Bind::I64(message_id),
                Bind::text(media_id.clone()),
            ],
        )
        .await
        .unwrap_or(0);
    if existing > 0 {
        return Ok(Some(false));
    }

    let mut width = msg.get("width").and_then(value_i64);
    let mut height = msg.get("height").and_then(value_i64);
    if media_type == "photo" && width.is_none() && height.is_none() {
        if let Ok((w, h)) = image::image_dimensions(&source) {
            width = Some(w as i64);
            height = Some(h as i64);
        }
    }
    let duration = msg
        .get("duration_seconds")
        .and_then(value_i64)
        .or_else(|| msg.get("duration").and_then(value_i64));
    let mime_type = msg.get("mime_type").and_then(Value::as_str);
    let stored_path = format!("{chat_id}/{dest_name}");

    db.execute(
        "INSERT INTO media \
         (account_id, id, message_id, chat_id, type, file_path, file_name, file_size, mime_type, \
          width, height, duration, downloaded, download_attempts, download_date) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, 0, ?) \
         ON CONFLICT (account_id, id) DO UPDATE SET \
         file_path = excluded.file_path, file_name = excluded.file_name, file_size = excluded.file_size, \
         mime_type = excluded.mime_type, width = excluded.width, height = excluded.height, \
         duration = excluded.duration, downloaded = 1, download_date = excluded.download_date",
        &[
            Bind::I64(ACCOUNT_ID),
            Bind::text(media_id),
            Bind::I64(message_id),
            Bind::I64(*chat_id),
            Bind::text(media_type),
            Bind::text(stored_path),
            Bind::text(dest_name),
            Bind::I64(file_size as i64),
            Bind::opt_text(mime_type.map(ToString::to_string)),
            Bind::opt_i64(width),
            Bind::opt_i64(height),
            Bind::opt_i64(duration),
            Bind::Date(util::now_naive()),
        ],
    )
    .await?;
    Ok(Some(true))
}

// ---------------------------------------------------------------------------
// JSON field helpers
// ---------------------------------------------------------------------------

fn value_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().map(|number| number as i64))
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        })
}

fn value_f64(value: &Value) -> Option<f64> {
    if value.is_boolean() {
        return None;
    }
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        })
}

fn python_compact_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(python_compact_json)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()),
                    python_compact_json(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn flatten_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => {
            let mut text = String::new();
            for part in parts {
                match part {
                    Value::String(piece) => text.push_str(piece),
                    Value::Object(_) => {
                        if let Some(piece) = part.get("text").and_then(Value::as_str) {
                            text.push_str(piece);
                        }
                    }
                    Value::Null => {}
                    other => text.push_str(&other.to_string()),
                }
            }
            text
        }
        Some(other) => other.to_string(),
    }
}

fn clean_sender_name(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn parse_from_id(from_id: Option<&str>) -> Option<i64> {
    let from_id = from_id?;
    for (prefix, multiplier) in [("user", 1i64), ("channel", -1i64), ("group", -1i64)] {
        if let Some(rest) = from_id.strip_prefix(prefix) {
            let raw = rest.parse::<i64>().ok()?;
            if prefix == "channel" {
                return Some(-(1_000_000_000_000 + raw));
            }
            return Some(raw * multiplier);
        }
    }
    None
}

fn derive_chat_id(export_id: i64, export_type: &str) -> i64 {
    match export_type {
        "personal_chat" | "bot_chat" | "saved_messages" => export_id,
        "private_group" => -export_id,
        "private_supergroup" | "public_supergroup" | "private_channel" | "public_channel" => {
            -(1_000_000_000_000 + export_id)
        }
        _ => export_id,
    }
}

fn parse_date(msg: &Value) -> Option<NaiveDateTime> {
    if let Some(raw) = msg.get("date_unixtime") {
        if let Some(seconds) = value_i64(raw) {
            if let Some(date) = Utc.timestamp_opt(seconds, 0).single() {
                return Some(date.naive_utc());
            }
        }
    }
    msg.get("date")
        .and_then(Value::as_str)
        .and_then(util::parse_naive)
}

fn parse_edited_date(msg: &Value) -> Option<NaiveDateTime> {
    if let Some(raw) = msg.get("edited_unixtime") {
        if let Some(seconds) = value_i64(raw) {
            if let Some(date) = Utc.timestamp_opt(seconds, 0).single() {
                return Some(date.naive_utc());
            }
        }
    }
    msg.get("edited")
        .and_then(Value::as_str)
        .and_then(util::parse_naive)
}

fn detect_media(msg: &Value) -> Option<(&'static str, String, Option<String>)> {
    if let Some(photo) = msg
        .get("photo")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        let name = Path::new(&photo.replace('\\', "/"))
            .file_name()
            .and_then(|name| name.to_str())
            .map(ToString::to_string);
        return Some(("photo", photo.to_string(), name));
    }
    if let Some(file) = msg
        .get("file")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        let supplied = msg
            .get("file_name")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(ToString::to_string);
        let name = supplied.or_else(|| {
            Path::new(&file.replace('\\', "/"))
                .file_name()
                .and_then(|name| name.to_str())
                .map(ToString::to_string)
        });
        let supplied_type = msg.get("media_type").and_then(Value::as_str).unwrap_or("");
        let media_type = MEDIA_TYPE_MAP
            .iter()
            .find(|entry| entry.0 == supplied_type)
            .map(|entry| entry.1)
            .unwrap_or("document");
        return Some((media_type, file.to_string(), name));
    }
    None
}

fn export_media_payload(msg: &Value, seen_at: NaiveDateTime) -> Option<(&'static str, Value)> {
    if let Some(poll) = msg.get("poll").and_then(Value::as_object) {
        let mut answers = Vec::new();
        let mut tally = Vec::new();
        for (index, answer) in poll
            .get("answers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .enumerate()
        {
            let Some(answer) = answer.as_object() else {
                continue;
            };
            let option = index.to_string();
            let mut item = Map::new();
            item.insert(
                "text".to_string(),
                Value::String(flatten_text(answer.get("text"))),
            );
            item.insert("option".to_string(), Value::String(option.clone()));
            answers.push(Value::Object(item));

            let mut entry = Map::new();
            entry.insert("option".to_string(), Value::String(option));
            entry.insert(
                "voters".to_string(),
                Value::from(
                    answer
                        .get("voters")
                        .and_then(value_f64)
                        .map(|value| value as i64)
                        .unwrap_or(0),
                ),
            );
            if let Some(chosen) = answer.get("chosen").and_then(Value::as_bool) {
                entry.insert("chosen".to_string(), Value::Bool(chosen));
            }
            tally.push(Value::Object(entry));
        }
        let mut payload = Map::new();
        payload.insert(
            "question".to_string(),
            Value::String(flatten_text(poll.get("question"))),
        );
        payload.insert("answers".to_string(), Value::Array(answers));
        if let Some(closed) = poll.get("closed").and_then(Value::as_bool) {
            payload.insert("closed".to_string(), Value::Bool(closed));
        }
        if let Some(total) = poll.get("total_voters").and_then(value_f64) {
            let mut results = Map::new();
            results.insert("total_voters".to_string(), Value::from(total as i64));
            results.insert("results".to_string(), Value::Array(tally));
            payload.insert("results".to_string(), Value::Object(results));
        }
        return Some(("poll", Value::Object(payload)));
    }

    if let Some(contact) = msg.get("contact_information").and_then(Value::as_object) {
        let mut payload = Map::new();
        for key in ["first_name", "last_name", "phone_number"] {
            if let Some(text) = contact.get(key).and_then(Value::as_str) {
                payload.insert(key.to_string(), Value::String(text.to_string()));
            }
        }
        return Some(("contact", Value::Object(payload)));
    }

    if msg.get("place_name").is_some() || msg.get("address").is_some() {
        let mut payload = Map::new();
        if let Some(title) = msg.get("place_name").and_then(Value::as_str) {
            payload.insert("title".to_string(), Value::String(title.to_string()));
        }
        if let Some(address) = msg.get("address").and_then(Value::as_str) {
            payload.insert("address".to_string(), Value::String(address.to_string()));
        }
        payload.extend(export_point(msg.get("location_information")));
        return Some(("venue", Value::Object(payload)));
    }

    if msg.get("location_information").is_some() {
        let mut payload = export_point(msg.get("location_information"));
        if let Some(period) = msg.get("live_location_period_seconds").and_then(value_f64) {
            payload.insert("period".to_string(), Value::from(period as i64));
            payload.insert(
                "at".to_string(),
                Value::String(util::format_naive(&seen_at)),
            );
            return Some(("geo_live", Value::Object(payload)));
        }
        return Some(("geo", Value::Object(payload)));
    }
    None
}

fn export_point(value: Option<&Value>) -> Map<String, Value> {
    let mut point = Map::new();
    let Some(value) = value.and_then(Value::as_object) else {
        return point;
    };
    let lat = value.get("latitude").and_then(value_f64);
    let long = value.get("longitude").and_then(value_f64);
    if let (Some(lat), Some(long)) = (lat, long) {
        point.insert("lat".to_string(), Value::from(lat));
        point.insert("long".to_string(), Value::from(long));
    }
    point
}

fn build_service_text(msg: &Value) -> String {
    let action = msg.get("action").and_then(Value::as_str).unwrap_or("");
    let actor = msg
        .get("actor")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            msg.get("from")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        });
    let mut parts = Vec::new();
    if let Some(actor) = actor {
        parts.push(actor.to_string());
    }
    let mapped = match action {
        "pin_message" => Some("pinned a message"),
        "phone_call" => Some("made a phone call"),
        "create_group" => Some("created the group"),
        "invite_members" => Some("invited members"),
        "remove_members" => Some("removed members"),
        "join_group_by_link" => Some("joined the group via invite link"),
        "join_group_by_request" => Some("joined the group via request"),
        "migrate_to_supergroup" => Some("upgraded to supergroup"),
        "migrate_from_group" => Some("migrated from group"),
        "edit_group_title" => Some("changed the group title"),
        "edit_group_photo" => Some("changed the group photo"),
        "delete_group_photo" => Some("removed the group photo"),
        "score_in_game" => Some("scored in a game"),
        "custom_action" => None,
        _ => None,
    };
    if let Some(mapped) = mapped {
        parts.push(mapped.to_string());
    } else if action == "custom_action" {
        parts.push(
            msg.get("text")
                .and_then(Value::as_str)
                .unwrap_or("performed an action")
                .to_string(),
        );
    } else if action.is_empty() {
        parts.push("performed an action".to_string());
    } else {
        parts.push(action.replace('_', " "));
    }
    if let Some(title) = msg
        .get("title")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        parts.push(format!("\"{title}\""));
    }
    if let Some(members) = msg
        .get("members")
        .and_then(Value::as_array)
        .filter(|members| !members.is_empty())
    {
        let names: Vec<String> = members
            .iter()
            .map(|member| match member {
                Value::String(name) => name.clone(),
                other => other.to_string(),
            })
            .collect();
        parts.push(names.join(", "));
    }
    parts.join(" ")
}

fn has_archived_name(row: Option<&Value>, keys: &[&str]) -> bool {
    let Some(row) = row else {
        return false;
    };
    keys.iter().any(|key| {
        row.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
    })
}

// ---------------------------------------------------------------------------
// Export path safety
// ---------------------------------------------------------------------------

fn resolve_control_file(root: &Path, name: &str) -> Option<PathBuf> {
    let candidate = root.join(name);
    resolve_export_control_file(root, &candidate)
}

fn resolve_export_control_file(root: &Path, candidate: &Path) -> Option<PathBuf> {
    if candidate
        .symlink_metadata()
        .map(|meta| meta.is_symlink())
        .unwrap_or(false)
    {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let resolved = candidate.canonicalize().ok()?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return None;
    }
    Some(resolved)
}

fn find_html_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(main) = resolve_control_file(root, "messages.html") {
        files.push(main);
    }
    let mut index = 2;
    loop {
        let candidate = root.join(format!("messages{index}.html"));
        if !candidate.exists()
            && !candidate
                .symlink_metadata()
                .map(|meta| meta.is_symlink())
                .unwrap_or(false)
        {
            break;
        }
        let Some(file) = resolve_export_control_file(root, &candidate) else {
            break;
        };
        files.push(file);
        index += 1;
    }
    files
}

fn resolve_export_media_path(root: &Path, relative_path: &str) -> Option<PathBuf> {
    if relative_path.is_empty() {
        return None;
    }
    let normalized = relative_path.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let relative = Path::new(&normalized);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let mut candidate = root.clone();
    for part in relative.components() {
        match part {
            Component::Normal(segment) => candidate.push(segment),
            _ => return None,
        }
        if fs::symlink_metadata(&candidate)
            .map(|meta| meta.is_symlink())
            .unwrap_or(false)
        {
            return None;
        }
    }
    let resolved = candidate.canonicalize().ok()?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return None;
    }
    Some(resolved)
}

// ---------------------------------------------------------------------------
// A tiny structural scanner for large full-account exports
// ---------------------------------------------------------------------------

fn json_skip_ws(data: &[u8], mut index: usize) -> usize {
    while index < data.len() && data[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

fn json_string_end(data: &[u8], index: usize) -> Option<usize> {
    if data.get(index) != Some(&b'"') {
        return None;
    }
    let mut i = index + 1;
    let mut escaped = false;
    while i < data.len() {
        let byte = data[i];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn json_matching(data: &[u8], index: usize) -> Option<usize> {
    let open = *data.get(index)?;
    if open != b'{' && open != b'[' {
        return None;
    }
    let close = if open == b'{' { b'}' } else { b']' };
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = index;
    while i < data.len() {
        let byte = data[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return if byte == close { Some(i + 1) } else { None };
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn json_skip_value(data: &[u8], index: usize) -> Option<usize> {
    let index = json_skip_ws(data, index);
    match *data.get(index)? {
        b'"' => json_string_end(data, index),
        b'{' | b'[' => json_matching(data, index),
        _ => {
            let mut i = index;
            while i < data.len() {
                let byte = data[i];
                if byte.is_ascii_whitespace() || matches!(byte, b',' | b'}' | b']') {
                    break;
                }
                i += 1;
            }
            Some(i)
        }
    }
}

fn json_key_at(data: &[u8], index: usize) -> Option<(String, usize)> {
    let index = json_skip_ws(data, index);
    let end = json_string_end(data, index)?;
    let key: String = serde_json::from_slice(&data[index..end]).ok()?;
    Some((key, end))
}

/// The `(start, end)` span of a value in a JSON object (`start..end`).
fn object_field_span(
    data: &[u8],
    start: usize,
    end: usize,
    wanted: &str,
) -> Option<(usize, usize)> {
    let mut i = json_skip_ws(data, start);
    if data.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = json_skip_ws(data, i);
        if data.get(i) == Some(&b'}') || i >= end {
            return None;
        }
        let (key, next) = json_key_at(data, i)?;
        i = json_skip_ws(data, next);
        if data.get(i) != Some(&b':') {
            return None;
        }
        i = json_skip_ws(data, i + 1);
        let value_end = json_skip_value(data, i)?;
        if key == wanted {
            return Some((i, value_end));
        }
        i = json_skip_ws(data, value_end);
        if data.get(i) == Some(&b',') {
            i += 1;
        }
    }
}

fn json_value_span(data: &[u8], start: usize, end: usize) -> anyhow::Result<(usize, usize)> {
    let start = json_skip_ws(data, start);
    let value_end = json_skip_value(data, start).ok_or_else(|| anyhow!("invalid JSON value"))?;
    Ok((start, value_end.min(end)))
}

fn json_root_span(data: &[u8]) -> anyhow::Result<(usize, usize)> {
    let start = json_skip_ws(data, 0);
    let end = json_matching(data, start)
        .ok_or_else(|| anyhow!("Export file is truncated or invalid JSON"))?;
    Ok((start, end))
}

fn array_item_spans(data: &[u8], start: usize, end: usize) -> anyhow::Result<Vec<(usize, usize)>> {
    let mut i = json_skip_ws(data, start);
    if data.get(i) != Some(&b'[') {
        bail!("invalid JSON array");
    }
    i += 1;
    let mut spans = Vec::new();
    loop {
        i = json_skip_ws(data, i);
        if data.get(i) == Some(&b']') || i >= end {
            break;
        }
        let item_end = json_skip_value(data, i)
            .ok_or_else(|| anyhow!("Export file is truncated or invalid JSON"))?;
        spans.push((i, item_end));
        i = json_skip_ws(data, item_end);
        match data.get(i) {
            Some(&b',') => i += 1,
            Some(&b']') => break,
            _ => bail!("Export file is truncated or invalid JSON"),
        }
    }
    Ok(spans)
}

// ---------------------------------------------------------------------------
// HTML export
// ---------------------------------------------------------------------------

fn selector(expr: &str) -> anyhow::Result<Selector> {
    Selector::parse(expr).map_err(|error| anyhow!("invalid HTML selector '{expr}': {error:?}"))
}

fn parse_html_export(files: &[PathBuf]) -> anyhow::Result<(String, Vec<Value>)> {
    let mut chat_name = "Unknown".to_string();
    let mut messages: Vec<Value> = Vec::new();
    let mut last_sender_name: Option<String> = None;

    for file in files {
        tracing::info!(
            target: "telegram_archive::telegram_import",
            "Parsing {}...",
            file.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| file.display().to_string())
        );
        let text =
            fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        let document = Html::parse_document(&text);

        if chat_name == "Unknown" {
            if let Ok(selector) = Selector::parse(".page_header .text.bold") {
                if let Some(header) = document.select(&selector).next() {
                    chat_name = collapse_text(&html_text(&header));
                }
            }
            if chat_name.is_empty() || chat_name == "Unknown" {
                if let Ok(selector) = Selector::parse(".page_header .content .text") {
                    if let Some(header) = document.select(&selector).next() {
                        chat_name = collapse_text(&html_text(&header));
                    }
                }
            }
        }

        let message_selector = selector("div.message")?;
        let body_selector = selector(".body")?;
        let from_selector = selector(".body > .from_name")?;
        let date_selector = selector(".date")?;
        let text_selector = selector(".body > .text")?;
        let reply_selector = selector(".reply_to a")?;
        let forwarded_selector = selector(".forwarded .from_name")?;
        let photo_selector = selector("a.photo_wrap")?;
        let media_wrap_selector = selector(".media_wrap")?;
        let media_selector = selector(".media")?;
        let link_selector = selector("a[href]")?;
        let description_selector = selector(".description")?;

        for message in document.select(&message_selector) {
            let id_attr = message.attr("id").unwrap_or("");
            let Some(message_id) = id_attr
                .strip_prefix("message")
                .and_then(|value| value.parse::<i64>().ok())
            else {
                continue;
            };
            let classes: Vec<&str> = message.value().classes().collect();
            let is_service = classes.contains(&"service");

            let Some(body) = message.select(&body_selector).next() else {
                continue;
            };

            if is_service {
                let text = collapse_text(&html_text(&body));
                let date_title = body
                    .select(&date_selector)
                    .next()
                    .or_else(|| message.select(&date_selector).next())
                    .and_then(|element| element.attr("title"))
                    .unwrap_or("");
                let date = parse_html_date(date_title);
                let mut msg = Map::new();
                msg.insert("id".to_string(), Value::from(message_id));
                msg.insert("type".to_string(), Value::String("service".to_string()));
                msg.insert("date".to_string(), Value::String(date.unwrap_or_default()));
                msg.insert("text".to_string(), Value::String(text));
                msg.insert(
                    "action".to_string(),
                    Value::String("custom_action".to_string()),
                );
                messages.push(Value::Object(msg));
                continue;
            }

            let sender_name = if let Some(element) = message.select(&from_selector).next() {
                let mut name = collapse_text(&html_text(&element));
                if let Some(index) = name.find(" via @") {
                    if index > 0 {
                        name = name[..index].trim().to_string();
                    }
                }
                last_sender_name = Some(name.clone());
                Some(name)
            } else {
                last_sender_name.clone()
            };

            let date_title = message
                .select(&date_selector)
                .next()
                .and_then(|element| element.attr("title"))
                .unwrap_or("");
            let date = parse_html_date(date_title);

            let text = message
                .select(&text_selector)
                .next()
                .map(|element| html_text(&element))
                .unwrap_or_default();

            let reply_to_id = message
                .select(&reply_selector)
                .next()
                .and_then(|element| element.attr("href"))
                .and_then(|href| {
                    let index = href.find("go_to_message")?;
                    href[index + "go_to_message".len()..]
                        .chars()
                        .take_while(|ch| ch.is_ascii_digit())
                        .collect::<String>()
                        .parse::<i64>()
                        .ok()
                });

            let forwarded_from = message
                .select(&forwarded_selector)
                .next()
                .map(|element| collapse_text(&html_text(&element)))
                .filter(|text| !text.is_empty());

            let mut msg = Map::new();
            msg.insert("id".to_string(), Value::from(message_id));
            msg.insert("type".to_string(), Value::String("message".to_string()));
            msg.insert("date".to_string(), Value::String(date.unwrap_or_default()));
            msg.insert(
                "from".to_string(),
                sender_name
                    .map(Value::String)
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            msg.insert("text".to_string(), Value::String(text));
            if let Some(reply) = reply_to_id {
                msg.insert("reply_to_message_id".to_string(), Value::from(reply));
            }
            if let Some(forward) = forwarded_from {
                msg.insert("forwarded_from".to_string(), Value::String(forward));
            }

            if let Some(photo_link) = message.select(&photo_selector).next() {
                if let Some(href) = safe_html_href(photo_link.attr("href")) {
                    msg.insert("photo".to_string(), Value::String(href));
                }
            } else if let Some(media_wrap) = message.select(&media_wrap_selector).next() {
                if let Some(media) = media_wrap.select(&media_selector).next() {
                    let media_classes: Vec<&str> = media.value().classes().collect();
                    let mut media_type = String::new();
                    let mut is_photo = false;
                    for (css, mapped) in [
                        ("media_photo", "photo"),
                        ("media_video", "video_file"),
                        ("media_voice_message", "voice_message"),
                        ("media_audio_file", "audio_file"),
                        ("media_video_message", "video_message"),
                        ("media_animation", "animation"),
                        ("media_sticker", "sticker"),
                        ("media_file", ""),
                        ("media_document", ""),
                    ] {
                        if media_classes.contains(&css) {
                            media_type = mapped.to_string();
                            is_photo = css == "media_photo";
                            break;
                        }
                    }
                    if let Some(link) = media.select(&link_selector).next() {
                        if let Some(href) = safe_html_href(link.attr("href")) {
                            if is_photo || media_type == "photo" {
                                msg.insert("photo".to_string(), Value::String(href));
                            } else {
                                let folder = href.split('/').next().unwrap_or("");
                                if media_type.is_empty() {
                                    media_type = html_folder_media_type(folder).to_string();
                                }
                                msg.insert("file".to_string(), Value::String(href.clone()));
                                msg.insert(
                                    "file_name".to_string(),
                                    Value::String(folder_file_name(&href)),
                                );
                                msg.insert("media_type".to_string(), Value::String(media_type));
                            }
                            if let Some(description) = media.select(&description_selector).next() {
                                if let Some(duration) =
                                    parse_html_duration(&collapse_text(&html_text(&description)))
                                {
                                    msg.insert(
                                        "duration_seconds".to_string(),
                                        Value::from(duration),
                                    );
                                }
                            }
                            messages.push(Value::Object(msg));
                            continue;
                        }
                    }
                } else if let Some(link) = media_wrap.select(&link_selector).next() {
                    if let Some(href) = safe_html_href(link.attr("href")) {
                        let folder = href.split('/').next().unwrap_or("");
                        if folder == "photos" || folder == "images" {
                            msg.insert("photo".to_string(), Value::String(href));
                        } else {
                            msg.insert("file".to_string(), Value::String(href.clone()));
                            msg.insert(
                                "file_name".to_string(),
                                Value::String(folder_file_name(&href)),
                            );
                            msg.insert(
                                "media_type".to_string(),
                                Value::String(html_folder_media_type(folder).to_string()),
                            );
                        }
                        messages.push(Value::Object(msg));
                        continue;
                    }
                }
            }

            messages.push(Value::Object(msg));
        }
    }

    Ok((chat_name, messages))
}

fn safe_html_href(href: Option<&str>) -> Option<String> {
    let href = href?;
    if href.is_empty() || href.starts_with('#') || href.starts_with("http") {
        return None;
    }
    Some(href.to_string())
}

fn html_folder_media_type(folder: &str) -> &'static str {
    match folder {
        "photos" | "images" => "photo",
        "video_files" => "video_file",
        "voice_messages" => "voice_message",
        "round_video_messages" => "video_message",
        "stickers" => "sticker",
        "files" => "",
        _ => "",
    }
}

fn folder_file_name(href: &str) -> String {
    href.rsplit(['/', '\\']).next().unwrap_or(href).to_string()
}

fn parse_html_duration(text: &str) -> Option<i64> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    match parts.as_slice() {
        [hours, minutes, seconds] => {
            let hours = hours.parse::<i64>().ok()?;
            let minutes = minutes.parse::<i64>().ok()?;
            let seconds = seconds.parse::<i64>().ok()?;
            Some(hours * 3600 + minutes * 60 + seconds)
        }
        [minutes, seconds] => {
            let minutes = minutes.parse::<i64>().ok()?;
            let seconds = seconds.parse::<i64>().ok()?;
            Some(minutes * 60 + seconds)
        }
        _ => None,
    }
}

fn parse_html_date(value: &str) -> Option<String> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let mut pieces = parts[0].split('.');
    let day = pieces.next()?;
    let month = pieces.next()?;
    let year = pieces.next()?;
    if pieces.next().is_some() {
        return None;
    }
    let offset = if parts.len() >= 3 && parts[2].starts_with("UTC") {
        let candidate = &parts[2][3..];
        if valid_utc_offset(candidate) {
            candidate
        } else {
            ""
        }
    } else {
        ""
    };
    Some(format!("{year}-{month}-{day}T{}{offset}", parts[1]))
}

fn valid_utc_offset(value: &str) -> bool {
    let positive = value.starts_with('+');
    let Some(rest) = value.strip_prefix('+').or_else(|| value.strip_prefix('-')) else {
        return false;
    };
    let mut parts = rest.split(':');
    let (Some(hours), Some(minutes), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let Ok(hours) = hours.parse::<u32>() else {
        return false;
    };
    let Ok(minutes) = minutes.parse::<u32>() else {
        return false;
    };
    if minutes > 59 {
        return false;
    }
    if positive {
        hours <= 14 && (hours < 14 || minutes == 0)
    } else {
        hours <= 13
    }
}

fn html_text(element: &ElementRef) -> String {
    // `inner_html` keeps `<br>` visible; the importer turns it into a newline
    // and drops every other tag, matching `get_text()` after the Python code
    // replaced each `<br>` with "\n".
    let html = element.inner_html();
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag = String::new();
    for ch in html.chars() {
        if in_tag {
            if ch == '>' {
                in_tag = false;
                if tag.trim_start().starts_with("br") {
                    out.push('\n');
                }
                tag.clear();
            } else {
                tag.push(ch);
            }
            continue;
        }
        if ch == '<' {
            in_tag = true;
            continue;
        }
        out.push(ch);
    }
    decode_entities(&out)
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        if let Some(end) = tail.find(';') {
            let entity = &tail[1..end];
            let decoded = match entity {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|ch| ch.to_string())
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|ch| ch.to_string()),
                _ => None,
            };
            if let Some(decoded) = decoded {
                out.push_str(&decoded);
                rest = &tail[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

fn collapse_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
