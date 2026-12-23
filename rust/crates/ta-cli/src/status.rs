// SPDX-License-Identifier: GPL-3.0-or-later
use crate::storage::{db_error, rows, with_db};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use std::path::Path;
use ta_command::{Context, Environment, Failure, HandlerResult};
use ta_db::Database;
use ta_export::backup;
use ta_schedule::{
    cron::Zone,
    status::{self, Backend, Media, StatusSource},
};

pub fn zone(env: &Environment) -> HandlerResult<Zone> {
    let name = env.get("TZ").filter(|v| !v.is_empty());
    Zone::local(name, Path::new("/etc/localtime")).map_err(|_| {
        Failure::failed(match name {
            Some(_) => "Invalid TZ.",
            None => "Cannot determine local time zone. Set TZ.",
        })
    })
}

struct Archive<'a>(&'a Database);

#[async_trait]
impl StatusSource for Archive<'_> {
    type Error = sqlx::Error;

    async fn backup_snapshot(&self) -> Result<(status::Backup, Option<String>), Self::Error> {
        let (last_run,progress,calculated): (Option<String>,Option<String>,Option<String>) = rows!(self.0, fetch_one, "SELECT
            MAX(CASE WHEN key='last_backup_time' THEN value END),
            MAX(CASE WHEN key='backup_in_progress' THEN value END),
            MAX(CASE WHEN key='stats_calculated_at' THEN value END)
            FROM metadata WHERE key IN ('last_backup_time','backup_in_progress','stats_calculated_at')")?;
        Ok((
            status::Backup {
                last_run,
                in_progress: progress.as_deref() == Some("1"),
            },
            calculated,
        ))
    }
    async fn metadata(&self, key: &str) -> Result<Option<String>, Self::Error> {
        let row: Option<(Option<String>,)> = rows!(
            self.0,
            fetch_optional,
            "SELECT value FROM metadata WHERE key=$1",
            key
        )?;
        Ok(row.and_then(|r| r.0))
    }

    async fn account_ids(&self) -> Result<Vec<i64>, Self::Error> {
        let ids: Vec<(i32,)> = rows!(self.0, fetch_all, "SELECT id FROM accounts")?;
        Ok(ids.into_iter().map(|r| i64::from(r.0)).collect())
    }

    async fn media(&self, max_attempts: i64) -> Result<Media, Self::Error> {
        const SQL: &str = "SELECT
            COUNT(*) FILTER (WHERE downloaded=1),
            COUNT(*) FILTER (WHERE downloaded=0 AND skip_reason IS NULL AND download_attempts < $1),
            COUNT(*) FILTER (WHERE downloaded=0 AND skip_reason IS NULL AND download_attempts >= $1),
            COUNT(*) FILTER (WHERE downloaded=0 AND skip_reason IS NOT NULL)
            FROM media WHERE downloaded=1 OR type NOT IN
            ('contact','geo','poll','venue','dice','invoice','story','giveaway',
             'giveaway_results','geo_live','game','unsupported')";
        let (downloaded, pending, exhausted, skipped): (i64, i64, i64, i64) =
            rows!(self.0, fetch_one, SQL, max_attempts)?;
        Ok(Media {
            downloaded: downloaded as u64,
            pending: pending as u64,
            exhausted: exhausted as u64,
            skipped: skipped as u64,
        })
    }

    async fn database(&self) -> status::Database {
        match self.0 {
            Database::Sqlite(pool) => status::Database {
                backend: Backend::Sqlite,
                size_bytes: std::fs::metadata(pool.connect_options().get_filename())
                    .ok()
                    .map(|m| m.len()),
            },
            Database::Postgres(pool) => status::Database {
                backend: Backend::PostgreSql,
                size_bytes: sqlx::query_scalar::<_, i64>(
                    "SELECT pg_database_size(current_database())",
                )
                .fetch_one(pool)
                .await
                .ok()
                .and_then(|n| n.try_into().ok()),
            },
        }
    }
}

// Keep the historical status diagnostic byte-for-byte for scripts that
// classify invalid SQLite files. The query describes the Python status
// lookup. Never interpolate a path, archive value, or driver error here.
fn status_open_error(error: ta_db::Error) -> Failure {
    if error != ta_db::Error::NotDatabase {
        return db_error(error);
    }
    Failure::failed(concat!(
        "Status failed: (sqlite3.DatabaseError) file is not a database\n",
        "[SQL: SELECT metadata.value \nFROM metadata \nWHERE metadata.\"key\" = ?]\n",
        "[SQL parameters hidden due to hide_parameters=True]\n",
        "(Background on this error at: https://sqlalche.me/e/20/4xp6)"
    ))
}

pub async fn status(ctx: Context<'_>, json: bool) -> HandlerResult<bool> {
    let cfg = ctx.config;
    let now = Utc::now();
    let snapshot = crate::storage::with_open_error(ctx.env, status_open_error, async |db| {
        db.initialize_viewer().await.map_err(db_error)?;
        status::collect_status(&Archive(db), cfg.media.max_media_download_attempts, now)
            .await
            .map_err(|_| Failure::failed("Check the archive schema with migrate."))
    })
    .await?;
    let listeners = if cfg.listener.enable_listener {
        cfg.accounts.len()
    } else {
        0
    };
    let local = zone(ctx.env)?;
    let problems = status::health_problems(
        &snapshot,
        &cfg.listener.schedule,
        now,
        local.clone(),
        listeners,
    )
    .map_err(|e| Failure::Failed(format!("Status failed: {e}")))?;
    if json {
        let mut report = serde_json::to_value(status::Report::new(&snapshot, &problems))
            .map_err(|_| Failure::failed("Cannot serialize status."))?;
        let outcome = match &local {
            Zone::Named(zone) => ta_viewer_shape::route_in("GET", "/api/status", &mut report, zone),
            // It reads the same file.
            Zone::File(_) => {
                ta_viewer_shape::route_in("GET", "/api/status", &mut report, &chrono::Local)
            }
        };
        if let Some(problem) = outcome.problems.first() {
            writeln!(ctx.err, "warning: status value sent unchanged at {problem}")?;
        }
        serde_json::to_writer_pretty(&mut *ctx.out, &report).map_err(|e| {
            match e.io_error_kind() {
                Some(kind) if ta_say::closed(&kind.into()) => Failure::Closed,
                _ => Failure::failed("Cannot write status."),
            }
        })?;
        writeln!(ctx.out)?;
    } else {
        writeln!(ctx.out, "{}", status::format_status(&snapshot, &problems))?;
    }
    Ok(problems.is_empty())
}

pub async fn stats(mut ctx: Context<'_>) -> HandlerResult {
    let raw = with_db(ctx.env, async |db| {
        db.initialize_viewer().await.map_err(db_error)?;
        Archive(db)
            .metadata("cached_stats")
            .await
            .map_err(|_| Failure::failed("Cannot read archive statistics."))
    })
    .await?;
    let data: Value = raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    backup::show_statistics(
        backup::Statistics {
            chats: data["chats"].as_u64().unwrap_or_default(),
            messages: data["messages"].as_u64().unwrap_or_default(),
            media_files: data["media_files"].as_u64().unwrap_or_default(),
            total_size_mb: data["total_size_mb"].as_number().cloned(),
        },
        &mut ctx.out,
    )?;
    Ok(())
}

pub async fn chats(mut ctx: Context<'_>) -> HandlerResult {
    type Chat = (
        i32,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    );
    let chats: Vec<Chat> = with_db(ctx.env, async |db| {
        db.initialize_viewer().await.map_err(db_error)?;
        rows!(
            db,
            fetch_all,
            "SELECT account_id,id,type,title,first_name,last_name,CAST(updated_at AS TEXT)
         FROM chats c ORDER BY (
            SELECT MAX(m.date) FROM messages m
            WHERE m.account_id=c.account_id AND m.chat_id=c.id
         ) DESC NULLS LAST, c.id DESC, c.account_id DESC"
        )
        .map_err(|_| Failure::failed("Cannot list chats."))
    })
    .await?;
    let data = chats
        .into_iter()
        .map(|(account, id, kind, title, first, last, updated)| {
            json!({
                "account_id": account, "id": id, "type": kind, "title": title,
                "first_name": first.as_deref().unwrap_or("None"),
                "last_name": last.as_deref().unwrap_or("None"),
                "updated_at": updated.replacen(' ', "T", 1)
            })
        })
        .collect::<Vec<_>>();
    backup::list_chats(&data, &mut ctx.out)?;
    Ok(())
}
