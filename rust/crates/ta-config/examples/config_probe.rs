#![recursion_limit = "512"]
//! Offline configuration probe for `rust/parity/upgrade/configs.py`.
//!
//! The driver starts this probe with a synthetic process environment and one
//! JSON request on stdin: `{"root": ..., "jail": ..., "refs": {value: id}}`.
//! The probe loads [Config::from_env], the loader the binaries use, and prints
//! one JSON projection that mirrors the Python probe in `configs.py`.
//!
//! Values that can carry credentials or personal data are never printed. They
//! are replaced by the id of the matching synthetic value in `refs`, or by
//! their length when nothing matches. Paths are printed relative to the
//! driver's scratch directories only.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use serde_json::{Value, json};
use ta_config::{
    AccountFilters, ChatType, Config, ConfigError, DeletionMode, LogLevel, PushMode, TelegramProxy,
};

const DOTENV_WARNING: &str = "Ignored malformed .env entry";

struct Ctx {
    root: String,
    jail: String,
    refs: BTreeMap<String, String>,
}

impl Ctx {
    fn secret(&self, value: &str) -> Value {
        if value.is_empty() {
            return json!("");
        }
        match self.refs.get(value) {
            Some(id) => json!({ "ref": id }),
            None => json!({ "other": value.chars().count() }),
        }
    }

    fn opt_secret(&self, value: Option<&str>) -> Value {
        value.map_or(Value::Null, |v| self.secret(v))
    }

    fn path(&self, path: &Path) -> Value {
        let text = path.to_string_lossy();
        for (base, label) in [(&self.root, "{ROOT}"), (&self.jail, "{JAIL}")] {
            if text == base.as_str() {
                return json!(label);
            }
            if let Some(rest) = text.strip_prefix(&format!("{base}/")) {
                return json!(format!("{label}/{rest}"));
            }
        }
        json!({ "outside": path.is_absolute() })
    }
}

fn chat_type(kind: &ChatType) -> &'static str {
    match kind {
        ChatType::Private => "private",
        ChatType::Groups => "groups",
        ChatType::Channels => "channels",
        ChatType::Bots => "bots",
    }
}

fn filters(f: &AccountFilters) -> Value {
    json!({
        "chat_ids": f.chat_ids,
        "chat_types": f.chat_types.iter().map(chat_type).collect::<Vec<_>>(),
        "global_include_ids": f.global.include_ids,
        "global_exclude_ids": f.global.exclude_ids,
        "private_include_ids": f.private.include_ids,
        "private_exclude_ids": f.private.exclude_ids,
        "groups_include_ids": f.groups.include_ids,
        "groups_exclude_ids": f.groups.exclude_ids,
        "channels_include_ids": f.channels.include_ids,
        "channels_exclude_ids": f.channels.exclude_ids,
        "priority_chat_ids": f.priority_chat_ids,
        "skip_media_chat_ids": f.skip_media_chat_ids,
        "global_include_folder_ids": f.global.include_folder_ids,
        "private_include_folder_ids": f.private.include_folder_ids,
        "groups_include_folder_ids": f.groups.include_folder_ids,
        "channels_include_folder_ids": f.channels.include_folder_ids,
        "whitelist_mode": f.whitelist_mode(),
        "has_folder_include_filters": f.has_folder_include_filters(),
    })
}

fn proxy(ctx: &Ctx, proxy: Option<&TelegramProxy>) -> Value {
    match proxy {
        None => Value::Null,
        Some(TelegramProxy::Socks5 {
            addr,
            port,
            rdns,
            auth,
        }) => json!({
            "type": "socks5",
            "addr": ctx.secret(addr),
            "port": port,
            "rdns": rdns,
            "username": ctx.opt_secret(auth.as_ref().map(|(u, _)| u.as_str())),
            "password": ctx.opt_secret(auth.as_ref().map(|(_, p)| p.as_str())),
            "secret": Value::Null,
        }),
        Some(TelegramProxy::MtProxy { addr, port, secret }) => json!({
            "type": "mtproxy",
            "addr": ctx.secret(addr),
            "port": port,
            "rdns": Value::Null,
            "username": Value::Null,
            "password": Value::Null,
            "secret": ctx.secret(secret),
        }),
    }
}

fn log_level(level: LogLevel) -> i64 {
    match level {
        LogLevel::NotSet => 0,
        LogLevel::Debug => 10,
        LogLevel::Info => 20,
        LogLevel::Warning => 30,
        LogLevel::Error => 40,
        LogLevel::Critical => 50,
    }
}

fn project(ctx: &Ctx, c: &Config) -> Value {
    let accounts: Vec<Value> = c
        .accounts
        .iter()
        .map(|a| {
            json!({
                "index": a.index,
                "api_id": ctx.opt_secret(a.api_id.map(|v| v.to_string()).as_deref()),
                "api_hash": ctx.opt_secret(a.api_hash.as_deref()),
                "phone": ctx.opt_secret(a.phone.as_deref()),
                "label": ctx.secret(&a.label),
                "session_name": a.session_name,
                "session_path": ctx.path(&a.session_path),
                "filters": filters(&a.filters),
            })
        })
        .collect();
    let topics: Vec<Value> = c
        .skip_topic_ids
        .snapshot()
        .into_iter()
        .map(|(chat, topics)| json!([chat, topics]))
        .collect();
    let m = &c.media;
    let l = &c.listener;
    let h = &c.event_webhook;
    let t = &c.transcription;
    let v = &c.viewer;
    let dotenv_warnings = c.warnings.iter().filter(|w| **w == DOTENV_WARNING).count();
    let credentials = if c.validate_credentials().is_ok() {
        "ok"
    } else {
        "error"
    };
    let deletion_mode = match l.deletion_mode {
        DeletionMode::Soft => "soft",
        DeletionMode::Hard => "hard",
    };
    let push_notifications = match v.push_notifications {
        PushMode::Off => "off",
        PushMode::Basic => "basic",
        PushMode::Full => "full",
    };
    // Outside json!: the macro splits on the comma inside BTreeMap<_, _>.
    let headers: BTreeMap<&str, Value> = h
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), ctx.secret(v)))
        .collect();
    json!({
        "outcome": "ok",
        "credentials": credentials,
        "api_id": ctx.opt_secret(c.api_id.map(|v| v.to_string()).as_deref()),
        "api_hash": ctx.opt_secret(c.api_hash.as_deref()),
        "phone": ctx.opt_secret(c.phone.as_deref()),
        "paths": {
            "backup_path": ctx.path(&c.backup_path),
            "media_path": ctx.path(&c.media_path),
            "database_path": ctx.path(&c.database_path),
            "session_dir": ctx.path(&c.session_dir),
            "session_path": ctx.path(&c.session_path),
        },
        "session_name": c.session_name,
        "accounts": accounts,
        "indexed_accounts": c.indexed_accounts,
        "telegram_proxy": proxy(ctx, c.telegram_proxy.as_ref()),
        "telegram_device_model": ctx.secret(&c.telegram_device_model),
        "log_level": log_level(c.log_level),
        "log_chat_titles": c.log_chat_titles,
        "media": {
            "download_media": m.download_media,
            "max_media_size_mb": m.max_media_size_mb,
            "download_media_types": m.download_media_types,
            "download_document_mime_types": m.download_document_mime_types,
            "download_document_mime_extensions": m.download_document_mime_extensions,
            "download_chat_description": m.download_chat_description,
            "media_open_cmd": ctx.secret(&m.media_open_cmd),
            "media_open_path_cmd": ctx.secret(&m.media_open_path_cmd),
            "download_timeout_seconds": m.download_timeout_seconds,
            "media_flood_sleep_threshold": m.media_flood_sleep_threshold,
            "dialog_flood_sleep_threshold": m.dialog_flood_sleep_threshold,
            "max_filename_bytes": m.max_filename_bytes,
            "max_media_download_attempts": m.max_media_download_attempts,
            "parallel_download_enabled": m.parallel_download_enabled,
            "parallel_download_min_size_mb": m.parallel_download_min_size_mb,
            "parallel_download_connections": m.parallel_download_connections,
            "parallel_download_part_size_kb": m.parallel_download_part_size_kb,
            "skip_media_delete_existing": m.skip_media_delete_existing,
            "download_youtube_videos": m.download_youtube_videos,
            "youtube_videos_delete_existing": m.youtube_videos_delete_existing,
        },
        "batch_size": c.batch_size,
        "checkpoint_interval": c.checkpoint_interval,
        "database_timeout": c.database_timeout,
        "filters": filters(&c.filters),
        "whitelist_resolve_dialog_limit": c.whitelist_resolve_dialog_limit,
        "exclude_delete_existing": c.exclude_delete_existing,
        "skip_topic_ids": topics,
        "sync": {
            "enabled": c.sync_deletions_edits,
            "days": c.sync_deletions_edits_days,
            "older_per_run": c.sync_deletions_edits_older_per_run,
            "window": c.sync_deletions_edits_window(),
            "older_budget": c.sync_deletions_edits_older_budget(),
        },
        "verify_media": c.verify_media,
        "fill_gaps": c.fill_gaps,
        "gap_threshold": c.gap_threshold,
        "listener": {
            "enable_listener": l.enable_listener,
            "schedule": l.schedule,
            "listen_edits": l.listen_edits,
            "listen_deletions": l.listen_deletions,
            "deletion_mode": deletion_mode,
            "listen_new_messages": l.listen_new_messages,
            "listen_new_messages_media": l.listen_new_messages_media,
            "listen_chat_actions": l.listen_chat_actions,
            "listen_reactions": l.listen_reactions,
            "reaction_debounce_seconds": l.reaction_debounce_seconds,
            "reaction_resweep_days": l.reaction_resweep_days,
            "reaction_resweep_max_per_chat": l.reaction_resweep_max_per_chat,
            "reaction_resweep_batch_delay_seconds": l.reaction_resweep_batch_delay_seconds,
            "mass_operation_threshold": l.mass_operation_threshold,
            "mass_operation_window_seconds": l.mass_operation_window_seconds,
            "mass_operation_buffer_delay": l.mass_operation_buffer_delay,
        },
        "event_webhook": {
            "enabled": h.enabled,
            "url": ctx.secret(&h.url),
            "method": h.method,
            "headers": headers,
            "events": h.events,
            "chat_ids": h.chat_ids,
            "body_template": ctx.secret(&h.body_template),
        },
        "transcription": {
            "enabled": t.enabled,
            "url": ctx.secret(&t.url),
            "api_key": ctx.secret(&t.api_key),
            "preset": t.preset,
            "provider": t.provider,
            "model": ctx.secret(&t.model),
            "hotwords": t.hotwords.iter().map(|w| ctx.secret(w)).collect::<Vec<_>>(),
            "types": t.types,
            "max_seconds": t.max_seconds,
            "max_upload_mb": t.max_upload_mb,
            "max_upload_mb_set": t.max_upload_mb_set,
            "language": ctx.secret(&t.language),
            "diarize": t.diarize,
            "callback_url": ctx.secret(&t.callback_url),
            "webhook_secret": ctx.secret(&t.webhook_secret),
            "backfill_per_run": t.backfill_per_run,
            "drain_interval_minutes": t.drain_interval_minutes,
            "ask_rate_limit": t.ask_rate_limit,
            "ask_max_open": t.ask_max_open,
            "priority_chat_ids": t.priority_chat_ids,
        },
        "follow_chat_migrations": c.follow_chat_migrations,
        "deduplicate_media": c.deduplicate_media,
        "viewer": {
            "display_chat_ids": v.display_chat_ids,
            "viewer_timezone": v.viewer_timezone.name(),
            "enable_notifications": v.enable_notifications,
            "push_notifications": push_notifications,
            "vapid_private_key": ctx.secret(&v.vapid_private_key),
            "vapid_public_key": ctx.secret(&v.vapid_public_key),
            "vapid_contact": ctx.secret(&v.vapid_contact),
            "stats_calculation_hour": v.stats_calculation_hour,
            "show_stats": v.show_stats,
        },
        "derived": {
            "max_media_size_bytes": m.get_max_media_size_bytes(),
            "parallel_download_min_size_bytes": m.get_parallel_download_min_size_bytes(),
            "parallel_download_part_size_bytes": m.get_parallel_download_part_size_bytes(),
        },
        "warnings": {
            "config": c.warnings.len() - dotenv_warnings,
            "dotenv": dotenv_warnings,
        },
    })
}

fn error(e: &ConfigError) -> Value {
    let (kind, names) = match e {
        ConfigError::Invalid { name, .. } => (
            "invalid",
            name.split(", ").map(str::to_owned).collect::<Vec<_>>(),
        ),
        ConfigError::Io(_) | ConfigError::Folder { .. } => ("io", vec![]),
    };
    // Names are filtered again by the driver against its key list.
    json!({ "outcome": "error", "error": { "kind": kind, "names": names } })
}

fn main() {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .expect("read request");
    let request: Value = serde_json::from_str(&input).expect("request is JSON");
    let text = |key: &str| request[key].as_str().expect("request field").to_owned();
    let refs = request["refs"]
        .as_object()
        .expect("refs object")
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().expect("ref id").to_owned()))
        .collect();
    let ctx = Ctx {
        root: text("root"),
        jail: text("jail"),
        refs,
    };
    let output = match Config::from_env() {
        Ok(config) => project(&ctx, &config),
        Err(e) => error(&e),
    };
    println!("{output}");
}
