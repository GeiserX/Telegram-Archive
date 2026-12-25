// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared custom emoji queue. Capture only notes new IDs. Rearming terminal
//! failures and scanning historical messages belong to CLI maintenance.
use crate::{complete, directory, receive};
use serde_json::{Value, json};
use sqlx::{Executor, QueryBuilder, Transaction};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use ta_db::{Database, clean};
use ta_messages::{CUSTOM_EMOJI_DIR, custom_emoji_file_name};
use ta_telegram::{
    Backup, Download, Error, FileOutcome, Result as Rpc,
    tl::{enums as e, types as t},
};
use tokio::time::{sleep, timeout};

const BATCH: usize = 100;
const MAX_BYTES: u64 = 512 * 1024;

/// For the snapshot capture mapper, which otherwise drops text entities.
/// Preserve Telegram's UTF-16 offsets. If a full formatter is available use
/// its entities directly, without appending these a second time.
pub fn spans(message: &e::Message) -> Vec<Value> {
    let e::Message::Message(m) = message else {
        return vec![];
    };
    m.entities.iter().flatten().filter_map(|entity| match entity {
        e::MessageEntity::CustomEmoji(a) if a.document_id > 0 && a.offset >= 0 && a.length > 0 => Some(json!({
            "type":"custom_emoji", "offset":a.offset, "length":a.length, "document_id":a.document_id
        })),
        _ => None,
    }).collect()
}

/// Insert within the owning message/edit or reaction transaction. Never
/// update first_seen, attempts or skip state on conflict.
pub async fn note<DB: sqlx::Database>(
    tx: &mut Transaction<'_, DB>,
    ids: impl IntoIterator<Item = i64>,
) -> Result<(), sqlx::Error>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: sqlx::IntoArguments<DB>,
    i64: sqlx::Encode<'static, DB> + sqlx::Type<DB>,
{
    let mut ids: Vec<_> = ids.into_iter().filter(|&id| id > 0).collect();
    ids.sort_unstable();
    ids.dedup();
    for chunk in ids.chunks(500) {
        let mut q = QueryBuilder::<DB>::new("INSERT INTO custom_emoji(document_id) ");
        q.push_values(chunk, |mut row, &id| {
            row.push_bind(id);
        });
        q.push(" ON CONFLICT(document_id) DO NOTHING");
        q.build().execute(&mut **tx).await?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    Backup,
    Listener,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub asked: usize,
    pub saved: usize,
    pub present: usize,
    pub unavailable: usize,
    pub unsupported: usize,
    pub oversize: usize,
    pub failed: usize,
    pub deferred: usize,
    pub flood: Option<u32>,
}

/// Use the account's flood-retry policy. Callers handle storage errors as
/// best effort. A flood is a report, never a failed backup or charged attempt.
pub async fn drain(
    db: &Database,
    root: &Path,
    source: Backup<'_>,
    pass: Pass,
) -> Result<Counts, sqlx::Error> {
    fetch(
        db,
        root,
        pass,
        |ids| async move { source.custom_emoji(&ids).await },
        |req, path| async move { source.download(&req, &path).await },
    )
    .await
    .inspect_err(|e| log_stop(&ta_db::describe_sqlx_error(e)))
}

fn log_stop(reason: &str) {
    ta_say::say!(
        Warn,
        "custom_emoji",
        "Custom emoji fetch stopped ({reason}); the rest wait for the next run"
    );
}

/// Run alongside the listener driver. Dropping this future cancels both
/// the timer and any in-flight download, including its staging directory.
pub async fn listen(db: &Database, root: &Path, source: Backup<'_>) {
    loop {
        sleep(Duration::from_secs(300)).await;
        let _ = drain(db, root, source, Pass::Listener).await;
    }
}

async fn fetch<D: Future<Output = Rpc<Vec<e::Document>>>, F: Future<Output = Rpc<FileOutcome>>>(
    db: &Database,
    root: &Path,
    pass: Pass,
    documents: impl Fn(Vec<i64>) -> D,
    save: impl Fn(Download, PathBuf) -> F,
) -> Result<Counts, sqlx::Error> {
    let mut counts = Counts::default();
    let Some(root) = ta_media::integrity::visible_media_root(root) else {
        return Ok(counts);
    };
    if pass == Pass::Listener
        && with_pool!(
            db,
            pool,
            sqlx::query("SELECT 1 FROM metadata WHERE key='backup_in_progress' AND value='1'")
                .fetch_optional(pool)
                .await?
                .is_some()
        )
    {
        return Ok(counts);
    }
    let (below, limit) = match pass {
        Pass::Backup => (3_i32, 500_i64),
        Pass::Listener => (1, 100),
    };
    let rows: Vec<(i64, i64)> = with_pool!(
        db,
        pool,
        sqlx::query_as(
            "SELECT document_id,count(*) OVER () FROM custom_emoji
         WHERE downloaded=0 AND skip_reason IS NULL AND attempts<$1 AND document_id>0
         ORDER BY first_seen, document_id LIMIT $2"
        )
        .bind(below)
        .bind(limit)
        .fetch_all(pool)
        .await?
    );
    let Some(&(_, total)) = rows.first() else {
        return Ok(counts);
    };
    counts.deferred = total as usize;
    let dir = match directory(&root, CUSTOM_EMOJI_DIR) {
        Ok(dir) => dir,
        Err(e) => {
            log_stop(&format!("I/O error ({:?})", e.kind()));
            return Ok(counts);
        }
    };
    let ids: Vec<_> = rows.into_iter().map(|(id, _)| id).collect();
    for (i, chunk) in ids.chunks(BATCH).enumerate() {
        if i != 0 {
            sleep(Duration::from_secs(1)).await;
        }
        let reply = documents(chunk.to_vec()).await;
        if let Err(Error::Flood { seconds, .. }) = reply {
            counts.flood = Some(seconds.max(1));
            break;
        }
        if let Err(e) = &reply {
            ta_say::say!(
                Warn,
                "custom_emoji",
                "Could not ask for custom emoji ({})",
                e.describe()
            );
        }
        counts.asked += chunk.len();
        for &id in chunk {
            let doc = reply.as_ref().ok().and_then(|docs| {
                docs.iter().find_map(|d| match d {
                    e::Document::Document(d) if d.id == id => Some(d),
                    _ => None,
                })
            });
            if let Some(doc) = doc {
                // A mount or directory can change while waiting for a batch.
                if !dir.canonicalize().is_ok_and(|p| p == dir) {
                    log_stop("the emoji folder changed");
                    return Ok(counts);
                }
                store(db, &dir, doc, &save, &mut counts, below).await?;
                if counts.flood.is_some() {
                    return Ok(counts);
                }
            } else if reply.is_err() {
                counts.failed += charge(db, id, "failed", below).await?;
            } else {
                counts.unavailable += charge(db, id, "unavailable", below).await?;
            }
            counts.deferred -= 1;
        }
    }
    Ok(counts)
}

fn log_download(reason: &str) {
    ta_say::say!(
        Warn,
        "custom_emoji",
        "Could not download a custom emoji ({reason})"
    );
}

async fn charge(db: &Database, id: i64, reason: &str, below: i32) -> Result<usize, sqlx::Error> {
    let attempt: Option<i32> = with_pool!(db, write tx, sqlx::query_scalar(
        "UPDATE custom_emoji SET attempts=attempts+1,skip_reason=CASE WHEN attempts>=2 THEN $2 ELSE NULL END
         WHERE document_id=$1 AND downloaded=0 AND skip_reason IS NULL AND attempts<$3 RETURNING attempts")
        .bind(id).bind(reason).bind(below).fetch_optional(&mut *tx).await?);
    Ok(usize::from(attempt == Some(3)))
}

async fn store<F: Future<Output = Rpc<FileOutcome>>>(
    db: &Database,
    dir: &Path,
    doc: &t::Document,
    save: impl Fn(Download, PathBuf) -> F,
    counts: &mut Counts,
    below: i32,
) -> Result<(), sqlx::Error> {
    let pg = db.is_postgres();
    let mut mime = doc.mime_type.to_ascii_lowercase();
    clean::fix(pg, &mut mime, 100);
    let name = custom_emoji_file_name(doc.id, &mime);
    let mut dimensions = (None, None);
    let mut alt = None;
    let mut color = false;
    for attr in &doc.attributes {
        match attr {
            e::DocumentAttribute::CustomEmoji(a) => {
                if !a.alt.is_empty() {
                    let short: String = a.alt.chars().take(64).collect();
                    alt = Some(clean::text(pg, &short, 64).into_owned());
                }
                color = a.text_color;
            }
            e::DocumentAttribute::ImageSize(a) if a.w > 0 && a.h > 0 => {
                dimensions = (Some(a.w), Some(a.h))
            }
            e::DocumentAttribute::Video(a) if a.w > 0 && a.h > 0 => {
                dimensions = (Some(a.w), Some(a.h))
            }
            _ => (),
        }
    }
    let skip = if name.is_none() {
        Some("unsupported")
    } else if doc.size > MAX_BYTES as i64 {
        Some("oversize")
    } else {
        None
    };
    let updated = with_pool!(db, write tx, sqlx::query(
        "UPDATE custom_emoji SET mime_type=$2,width=$3,height=$4,alt=$5,text_color=$6,skip_reason=$7
         WHERE document_id=$1 AND downloaded=0 AND skip_reason IS NULL AND attempts<$8")
        .bind(doc.id).bind(mime).bind(dimensions.0).bind(dimensions.1).bind(alt)
        .bind(i32::from(color)).bind(skip).bind(below).execute(&mut *tx).await?.rows_affected());
    if updated == 0 {
        return Ok(());
    }
    let Some(name) = name else {
        counts.unsupported += 1;
        return Ok(());
    };
    if skip.is_some() {
        counts.oversize += 1;
        return Ok(());
    }
    let path = dir.join(&name);
    let minimum = doc.size.max(1) as u64;
    let mut saved = false;
    if !complete(&path, minimum)
        && let Ok(mut request) = Download::document(doc, MAX_BYTES)
    {
        // Telegram's declared size is a lower bound here. receive checks
        // both ends before making the file visible to another worker.
        request.expected_bytes = (minimum == MAX_BYTES).then_some(MAX_BYTES);
        match timeout(
            Duration::from_secs(60),
            receive(request, &path, minimum, false, save),
        )
        .await
        {
            Ok(Err(Error::Flood { seconds, .. })) => {
                counts.flood = Some(seconds.max(1));
                return Ok(());
            }
            Ok(Ok(FileOutcome::Saved { .. })) => saved = true,
            Ok(Ok(FileOutcome::Exists)) => {}
            Ok(Err(e)) => log_download(&e.describe()),
            Err(_) => log_download("no answer within 60s"),
        }
    }
    if dir.canonicalize().is_ok_and(|p| p == dir) && complete(&path, minimum) {
        let changed = with_pool!(
            db,
            write tx,
            sqlx::query(
                "UPDATE custom_emoji SET downloaded=1,download_date=$3,file_name=$2
             WHERE document_id=$1 AND downloaded=0 AND skip_reason IS NULL"
            )
            .bind(doc.id)
            .bind(name)
            .bind(ta_db::Stamp(ta_clock::now().naive_utc()))
            .execute(&mut *tx)
            .await?
            .rows_affected()
        );
        if saved {
            counts.saved += changed as usize;
        } else {
            counts.present += changed as usize;
        }
    } else {
        counts.failed += charge(db, doc.id, "failed", below).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
