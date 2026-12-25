// SPDX-License-Identifier: GPL-3.0-or-later
//! The retry queue is the archive itself. No transaction spans an RPC, and
//! nothing is charged until a lookup is definitive or a transfer has failed.
use super::{
    AccountScopedConfig, BTreeMap, Database, Error, Ids, PeerId, Reader, Source, e, rows, t,
};
use chrono::{DateTime, NaiveDateTime};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io, path::Path, time::Duration};
use ta_backup::Error as ArchiveError;
use ta_capture::{Attachment, CaptureError, RefreshPolicy};
use ta_config::{Config, MediaConfig};
use ta_db::clean;
use ta_media::download::{self, DeclaredSize, DownloadOutcome, StoredFile};
use ta_telegram::{Backup, Download, DownloadOptions, FileOutcome, Options, Parallel, Retry};
use tokio::sync::oneshot;

/// Whether a record of another attachment names this row's stored path, or
/// recorded the same bytes, which deduplication shares. A database error
/// counts as shared: the old file is then left as it is.
async fn shared_with_another(
    db: &Database,
    account: i32,
    id: &str,
    file: Option<&str>,
    path: Option<&str>,
    hashes: [Option<String>; 2],
) -> bool {
    let [first, second] = hashes;
    let found: Result<Option<(i32,)>, _> = rows!(
        db,
        fetch_optional,
        "SELECT 1 FROM media WHERE account_id=$1 AND id<>$2
           AND telegram_file_id IS DISTINCT FROM $3
           AND (file_path=$4 OR content_hash=$5 OR content_hash=$6)
         UNION ALL
         SELECT 1 FROM media_versions WHERE account_id=$1 AND media_id<>$2
           AND telegram_file_id IS DISTINCT FROM $3
           AND (file_path=$4 OR content_hash=$5 OR content_hash=$6)
         LIMIT 1",
        account,
        id,
        file,
        path,
        first,
        second
    );
    !matches!(found, Ok(None))
}

#[cfg(test)]
mod tests;

const LIMIT: usize = 1000;

struct Item {
    id: String,
    chat: i64,
    message: i32,
    kind: String,
    attempts: i32,
    file: Option<String>,
    name: Option<String>,
    path: Option<String>,
    hash: Option<String>,
    size: Option<i64>,
}

#[derive(Default)]
struct Report {
    oversize: usize,
    filtered: usize,
    cleared: usize,
    capped: usize,
    downloaded: usize,
    skipped: usize,
    failed: usize,
    twins: u64,
}

struct Pass<'a> {
    db: &'a Database,
    account: i32,
    cfg: &'a Config,
    skip: &'a Ids,
    // MEDIA_REFRESH_MAX_ATTEMPTS and MEDIA_REFRESH_TIMEOUT_SECONDS. 9.x's
    // retry pass (telegram_backup.py:3052) reaches the same download loop
    // as the archive pass (:5416, :5471 -> :4962-4964, refresh at :4901).
    refresh: &'a RefreshPolicy,
}

type Fields = (
    String,
    Option<i64>,
    Option<i64>,
    String,
    i32,
    i32,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    // The stored message, when there is one, and its forum topic.
    Option<i64>,
    Option<i64>,
);

pub(super) fn filtered(
    cfg: &MediaConfig,
    kind: &str,
    mime: Option<&str>,
    name: Option<&str>,
) -> bool {
    !cfg.should_download_media_type(Some(kind))
        || (kind == "document" && !document_kept(cfg, mime, name))
}

/// 9.x's SQL mirror of the document filter (`_document_mime_condition`). It is
/// never stricter than the predicate: a row it keeps stays pending, and the
/// drain decides from the live message. A MIME type with `;parameters` matches
/// on its prefix, and a name matches on its ending, so `.pdf` alone is kept.
fn document_kept(cfg: &MediaConfig, mime: Option<&str>, name: Option<&str>) -> bool {
    let types = &cfg.download_document_mime_types;
    if types.is_empty() || (mime.is_none() && name.is_none()) {
        return true;
    }
    // SQLite's LOWER and LIKE fold ASCII letters only, so U+212A KELVIN SIGN
    // never matches `k` there. Fold the same way on both sides.
    let mime = mime.unwrap_or_default().to_ascii_lowercase();
    let name = name.unwrap_or_default().to_ascii_lowercase();
    types.contains(&mime)
        || types.iter().any(|t| {
            mime.strip_prefix(t.to_ascii_lowercase().as_str())
                .is_some_and(|rest| rest.contains(';'))
        })
        || cfg
            .download_document_mime_extensions
            .iter()
            .any(|extension| name.ends_with(extension.to_ascii_lowercase().as_str()))
}

impl Pass<'_> {
    // Walk by stable row ID, retaining only the 1,000 least tried candidates.
    // The SQL limit bounds one page, never the number of rows reclassified.
    async fn queue(&self, report: &mut Report) -> ta_backup::Result<Vec<Item>> {
        let mut work = BTreeMap::new();
        let mut cursor = String::new();
        let cfg = &self.cfg.media;
        loop {
            let page: Vec<Fields> =
                rows!(self.db, fetch_all,
                "SELECT md.id,md.chat_id,md.message_id,md.type,md.downloaded,md.download_attempts,
                 md.skip_reason,md.mime_type,md.file_name,md.file_size,md.telegram_file_id,
                 md.file_path,md.content_hash,ms.id,ms.reply_to_top_id FROM media md
                 LEFT JOIN messages ms ON ms.account_id=md.account_id AND ms.chat_id=md.chat_id
                 AND ms.id=md.message_id
                 WHERE md.account_id=$1 AND md.id>$2 AND md.type IS NOT NULL
                 AND (md.downloaded=0 OR md.skip_reason IN ('oversize','filtered'))
                 ORDER BY md.id LIMIT 512",
                self.account, &cursor)?;
            let Some(last) = page.last() else { break };
            cursor.clone_from(&last.0);
            for (
                id,
                chat,
                message,
                kind,
                saved,
                attempts,
                reason,
                mime,
                name,
                size,
                file,
                path,
                hash,
                stored,
                topic,
            ) in page
            {
                if ta_messages::METADATA_ONLY_MEDIA_TYPES.contains(&kind.as_str()) {
                    continue;
                }
                let over = size.is_some_and(|n| n > cfg.get_max_media_size_bytes());
                let declined = chat.is_some_and(|c| self.skip.contains(&c))
                    || filtered(cfg, &kind, mime.as_deref(), name.as_deref());
                let old = reason.as_deref();
                let new = match old {
                    Some("oversize" | "filtered") | None if saved != 0 => None,
                    Some("filtered") if declined => old,
                    Some("oversize" | "filtered") | None if over => Some("oversize"),
                    Some("oversize" | "filtered") | None if declined => Some("filtered"),
                    Some("oversize" | "filtered") => None,
                    _ => old,
                };
                if old != new {
                    let changed = execute!(self.db,
                        "UPDATE media SET skip_reason=$3 WHERE account_id=$1 AND id=$2
                         AND downloaded=$4 AND skip_reason IS NOT DISTINCT FROM $5 AND type=$6
                         AND chat_id IS NOT DISTINCT FROM $7 AND file_name IS NOT DISTINCT FROM $8
                         AND mime_type IS NOT DISTINCT FROM $9 AND file_size IS NOT DISTINCT FROM $10",
                        self.account, &id, new, saved, old, &kind, chat, &name, &mime, size)?;
                    if changed == 0 {
                        continue;
                    }
                    report.cleared += usize::from(old.is_some());
                    report.oversize += usize::from(new == Some("oversize"));
                    report.filtered += usize::from(new == Some("filtered"));
                }
                if saved != 0 || new.is_some() {
                    continue;
                }
                if i64::from(attempts) >= cfg.max_media_download_attempts {
                    report.capped += 1;
                    continue;
                }
                // A topic SKIP_TOPIC_IDS skips, known from the stored message:
                // the row must not take a place an eligible row needs.
                // `process` still checks the live message.
                if let (Some(chat), Some(_)) = (chat, stored)
                    && self.cfg.should_skip_topic(chat, topic)
                {
                    report.skipped += 1;
                    continue;
                }
                let (Some(chat), Some(message)) = (
                    chat.filter(|&c| c != 0),
                    message
                        .and_then(|m| i32::try_from(m).ok())
                        .filter(|&i| i > 0),
                ) else {
                    continue;
                };
                work.insert(
                    (attempts, id.clone()),
                    Item {
                        id,
                        chat,
                        message,
                        kind,
                        attempts,
                        file,
                        name,
                        path,
                        hash,
                        size,
                    },
                );
                if work.len() > LIMIT {
                    work.pop_last();
                }
            }
        }
        Ok(work.into_values().collect())
    }

    /// Nothing was replaced: the row changed meanwhile, or its key is already
    /// a version. Only the second one has a line, and a failed look has none.
    async fn unkept(&self, id: &str) {
        let taken: sqlx::Result<Option<(i32,)>> = async {
            Ok(rows!(
                self.db,
                fetch_optional,
                "SELECT 1 FROM media_versions WHERE account_id=$1 AND media_id=$2",
                self.account,
                id
            )?)
        }
        .await;
        if matches!(taken, Ok(Some(_))) {
            ta_say::say!(
                Warn,
                "db.adapter",
                "Could not keep replaced media as a version; the row is unchanged"
            );
        }
    }

    async fn charge(&self, row: &Item) -> ta_backup::Result<()> {
        execute!(
            self.db,
            "UPDATE media SET download_attempts=download_attempts+1
             WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4
             AND downloaded=0 AND skip_reason IS NULL AND download_attempts=$5
             AND telegram_file_id IS NOT DISTINCT FROM $6 AND download_attempts<2147483647",
            self.account,
            row.chat,
            i64::from(row.message),
            &row.id,
            row.attempts,
            &row.file
        )?;
        Ok(())
    }
}

fn stop(error: &Error) -> bool {
    matches!(
        error,
        Error::Stopped
            | Error::Cancelled
            | Error::WrongAccount
            | Error::Unauthorized
            | Error::Store
    )
}

/// The media passes' reader. No request sleeps for a FloodWait: [waited] does.
/// Only a transfer waits inside its request, up to MEDIA_FLOOD_SLEEP_THRESHOLD,
/// so that it goes on at its offset, as in 9.x (telegram_backup.py:609-662).
pub(super) fn reader<'a>(source: Backup<'a>, cfg: &Config) -> Backup<'a> {
    source
        .with_retry(Retry {
            max_wait: Duration::ZERO,
            ..Retry::from_env()
        })
        .hand_back_floods(true)
        .with_short_floods(cfg.media.media_flood_sleep_threshold)
}

/// Repeats `call` after a FloodWait within MAX_FLOOD_RETRIES and
/// MAX_FLOOD_WAIT_SECONDS. The wait is outside `call` and its own [timed]
/// limit, as in 9.x (telegram_backup.py:4947-4963, :4973-4992). A wait of up to
/// `inside` seconds was already repeated inside the request, so it ends here.
/// The log lines give the call its `name` in 9.x.
pub(super) async fn waited<T, F: Future<Output = ta_telegram::Result<T>>>(
    inside: i64,
    name: &'static str,
    call: impl Fn() -> F,
) -> ta_telegram::Result<T> {
    let mut failure = 0;
    loop {
        let result = call().await;
        let Err(Error::Flood { seconds, .. }) = result else {
            return result;
        };
        let retry = Retry::from_env();
        // A wait of 0 counts as 1, as in 9.x's Telethon.
        let least = seconds.max(1);
        if i64::from(least) <= inside {
            return result;
        }
        let pause = retry.after_flood(failure, least);
        retry.log_flood(name, failure, least, pause);
        if failure >= retry.retries || Duration::from_secs(least.into()) > retry.max_wait {
            return result;
        }
        tokio::time::sleep(pause).await;
        failure += 1;
    }
}

/// Ok(None) is a call that ran out of its limit.
pub(super) async fn timed<T>(
    limit: Option<Duration>,
    call: impl Future<Output = ta_telegram::Result<T>>,
) -> ta_telegram::Result<Option<T>> {
    match limit {
        Some(limit) => tokio::time::timeout(limit, call).await.ok().transpose(),
        None => call.await.map(Some),
    }
}

/// DOWNLOAD_TIMEOUT_SECONDS. 0 or less turns it off.
pub(super) fn download_limit(policy: &MediaConfig) -> Option<Duration> {
    let seconds = policy.download_timeout_seconds;
    (seconds > 0).then(|| Duration::from_secs(seconds as u64))
}

pub(super) trait Transfer: Source {
    async fn save(
        &self,
        file: &Download,
        path: &Path,
        options: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome>;
}

impl Transfer for Reader<'_> {
    async fn save(
        &self,
        file: &Download,
        path: &Path,
        options: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        let source = self.source.only_short_floods();
        source.download_with(file, path, options).await
    }
}

struct Live {
    file: Attachment,
    name: String,
    mime: String,
    size: i64,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<i32>,
    reason: Option<&'static str>,
}

pub(super) fn youtube(media: &e::MessageMedia) -> bool {
    matches!(media, e::MessageMedia::WebPage(w) if matches!(&w.webpage, e::WebPage::Page(p)
        if p.document.is_some() && ta_messages::is_youtube_url(&p.url)))
}

// Use the capture mapper for TL classification and rendition selection. Its
// normal admission gates discard declined files, so apply them here after
// extracting identity and metadata, including on old identity-only rows.
fn observe(
    scope: &AccountScopedConfig<'_>,
    cfg: &MediaConfig,
    row: &Item,
    m: &t::Message,
) -> Option<Live> {
    let (mapped, _) = ta_capture::convert(
        e::Message::Message(m.clone()),
        &ta_capture::Names::new(),
        scope,
        0,
        row.chat,
    )
    .ok()??;
    let mut file = mapped.file?;
    if file.id == 0 {
        return None;
    }
    let doc = mapped.message.document?;
    let size = i64::try_from(doc.size).ok()?;
    let kind = file.kind;
    file.download.max_bytes = cfg.get_max_media_size_bytes() as u64;
    let reason = if filtered(cfg, kind, Some(&doc.mime_type), Some(&doc.name)) {
        Some("filtered")
    } else if size > cfg.get_max_media_size_bytes() {
        Some("oversize")
    } else {
        None
    };
    let id = file.id.to_string();
    let name = if doc.name.is_empty() {
        ta_messages::fallback_media_filename(Some(&id), kind, Some(&doc.mime_type), None)
    } else {
        ta_messages::try_build_media_filename(
            &id,
            &doc.name,
            cfg.max_filename_bytes.max(0) as usize,
        )
        .ok()?
    };
    let (photo, document) = match m.media.as_ref()? {
        e::MessageMedia::Photo(p) => (p.photo.as_ref(), None),
        e::MessageMedia::Document(d) => (None, d.document.as_ref()),
        e::MessageMedia::WebPage(w) => {
            let e::WebPage::Page(p) = &w.webpage else {
                return None;
            };
            let (photo, document, _) = ta_capture::preview_file(p);
            (photo, document)
        }
        _ => return None,
    };
    let mut dimensions = None;
    let mut duration = None;
    if let Some(e::Photo::Photo(p)) = photo {
        dimensions = p.sizes.iter().find_map(|s| match s {
            e::PhotoSize::Size(v) if i64::from(v.size) == size => Some((v.w, v.h)),
            e::PhotoSize::Progressive(v) if i64::from(*v.sizes.iter().max()?) == size => {
                Some((v.w, v.h))
            }
            _ => None,
        });
    } else if let Some(e::Document::Document(d)) = document {
        for attr in &d.attributes {
            match attr {
                e::DocumentAttribute::Audio(a) => duration = Some(a.duration),
                e::DocumentAttribute::Video(v) => {
                    dimensions = Some((v.w, v.h));
                    // Unknown, as in 9.x, rather than a false length.
                    let seconds = v.duration.round_ties_even();
                    duration = (seconds.abs() < 2_147_483_648.0).then_some(seconds as i32);
                }
                e::DocumentAttribute::ImageSize(i) => dimensions = Some((i.w, i.h)),
                _ => {}
            }
        }
    }
    let (width, height) = dimensions.unzip();
    Some(Live {
        file,
        name,
        mime: doc.mime_type,
        size,
        width,
        height,
        duration,
        reason,
    })
}

type Caption = (
    Option<String>,
    NaiveDateTime,
    Option<NaiveDateTime>,
    Option<i32>,
    Option<String>,
);

fn entities(message: &t::Message) -> Value {
    use ta_telegram::tl::Serializable;
    let input = message
        .entities
        .iter()
        .flatten()
        .map(|entity| {
            use e::MessageEntity::*;
            let bytes = entity.to_bytes();
            let mut kind =
                ta_telegram::tl::name_for_id(u32::from_le_bytes(bytes[..4].try_into().unwrap()))
                    .to_owned();
            if let Some(first) = kind.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            let mut data = json!({"_":kind,"offset":entity.offset(),"length":entity.length()});
            match entity {
                Pre(a) => data["language"] = json!(a.language),
                TextUrl(a) => data["url"] = json!(a.url),
                MentionName(a) => data["user_id"] = a.user_id.into(),
                CustomEmoji(a) => data["document_id"] = a.document_id.into(),
                Blockquote(a) => data["collapsed"] = a.collapsed.into(),
                _ => {}
            }
            data
        })
        .collect();
    json!(ta_messages::serialize_message_entities(&Value::Array(
        input
    )))
}

impl Pass<'_> {
    // Same lock order as capture. Commit the old caption, media version and
    // empty new current row together, before touching the network or filesystem.
    async fn replace(
        &self,
        row: &mut Item,
        stored: &str,
        m: &t::Message,
        live: &Live,
    ) -> ta_backup::Result<bool> {
        let Some(edit) = m
            .edit_date
            .and_then(|s| DateTime::from_timestamp(s.into(), 0))
            .map(|t| t.naive_utc())
        else {
            return Ok(false);
        };
        let (a, c, i) = (self.account, row.chat, i64::from(row.message));
        let next_file = live.file.id.to_string();
        let kind = live.file.kind;
        let pg = self.db.is_postgres();
        macro_rules! apply {
            ($tx:ident) => {{
                let current: Option<Caption> = sqlx::query_as(
                    "SELECT text,date,edit_date,edit_hide,raw_data FROM messages
                     WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND is_deleted=0")
                    .bind(a).bind(c).bind(i).fetch_optional(&mut *$tx).await?;
                let Some((text, date, previous, hidden, raw)) = current else { return Ok(false) };
                if previous.is_some_and(|old| edit < old || (edit == old && m.edit_hide)) {
                    return Ok(false);
                }
                let since = if hidden == Some(1) { date } else { previous.unwrap_or(date) };
                let mut data: Value = match raw.as_deref() {
                    None | Some("") => json!({}),
                    Some(raw) => match serde_json::from_str::<Value>(raw) {
                        Ok(v) if v.is_object() => v,
                        _ => return Ok(false),
                    },
                };
                let prefix = format!("{c}_{i}_{kind}_v");
                let used: Vec<(String,)> = sqlx::query_as(
                    "SELECT id FROM media WHERE account_id=$1 AND id LIKE $2
                     UNION ALL SELECT media_id FROM media_versions WHERE account_id=$1 AND media_id LIKE $2")
                    .bind(a).bind(format!("{prefix}%")).fetch_all(&mut *$tx).await?;
                let suffix = used.iter().filter_map(|(s,)| s.strip_prefix(&prefix)?.parse::<u64>().ok())
                    .max().unwrap_or_default().checked_add(1).ok_or(ArchiveError::Invalid)?;
                let new_id = format!("{prefix}{suffix}");
                let kept = sqlx::query(
                    "INSERT INTO media_versions(account_id,chat_id,message_id,media_id,type,telegram_file_id,
                     file_path,file_name,file_size,mime_type,width,height,duration,content_hash,downloaded,
                     download_date,skip_reason,first_seen,date,captured_at,source)
                     SELECT account_id,chat_id,message_id,id,type,$5,file_path,file_name,file_size,mime_type,
                     width,height,duration,content_hash,downloaded,download_date,skip_reason,created_at,$6,
                     CURRENT_TIMESTAMP,'backup' FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
                     AND id=$4 AND downloaded=0 AND telegram_file_id IS NOT DISTINCT FROM $7
                     AND file_name IS NOT DISTINCT FROM $8 AND download_attempts=$9 AND skip_reason IS NULL
                     ON CONFLICT(account_id,media_id) DO NOTHING")
                    .bind(a).bind(c).bind(i).bind(&row.id).bind(stored).bind(since)
                    .bind(&row.file).bind(&row.name).bind(row.attempts).execute(&mut *$tx).await?;
                if kept.rows_affected() != 1 {
                    let _ = $tx.rollback().await;
                    self.unkept(&row.id).await;
                    return Ok(false);
                }
                let changed = sqlx::query(
                    "UPDATE media SET id=$5,type=$6,telegram_file_id=$7,file_name=NULL,file_path=NULL,
                     file_size=NULL,mime_type=NULL,width=NULL,height=NULL,duration=NULL,content_hash=NULL,
                     download_date=NULL,download_attempts=0,created_at=CURRENT_TIMESTAMP
                     WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4 AND downloaded=0
                     AND telegram_file_id IS NOT DISTINCT FROM $8 AND file_name IS NOT DISTINCT FROM $9
                     AND download_attempts=$10 AND skip_reason IS NULL")
                    .bind(a).bind(c).bind(i).bind(&row.id).bind(&new_id).bind(kind).bind(&next_file)
                    .bind(&row.file).bind(&row.name).bind(row.attempts).execute(&mut *$tx).await?;
                if changed.rows_affected() != 1 { return Ok(false); }
                let spans = data.get("entities").filter(|v| v.as_array().is_some_and(|a| !a.is_empty()));
                let rich = data.get("rich_message").filter(|v| v.is_object());
                let mut payload = json!({"chat_id":c,"date":since.format("%FT%T%.6f").to_string(),
                    "message_id":i,"text":text});
                // A version that cannot be stored does not stop the new file.
                // The message then keeps its text: that is the only copy. Its
                // edit date stays too, so the next check for edits sees the edit.
                sqlx::query("SAVEPOINT message_version").execute(&mut *$tx).await?;
                let stored: ta_backup::Result<()> = async {
                    for salted in [false, true] {
                        if salted { payload["entities"] = json!(spans); }
                        payload.sort_all_objects();
                        let hash = hex::encode(Sha256::digest(payload.to_string()));
                        let inserted = sqlx::query(
                            "INSERT INTO message_versions(account_id,chat_id,message_id,text,date,change_hash,
                             source,entities,rich_message) VALUES($1,$2,$3,$4,$5,$6,'backup',$7,$8)
                             ON CONFLICT(account_id,change_hash) DO NOTHING")
                            .bind(a).bind(c).bind(i).bind(&text).bind(since).bind(&hash)
                            .bind(spans.map(Value::to_string)).bind(rich.map(Value::to_string))
                            .execute(&mut *$tx).await?;
                        if inserted.rows_affected() != 0 || salted { break; }
                        let (prior, source): (Option<String>, Option<String>) = sqlx::query_as(
                            "SELECT entities,source FROM message_versions WHERE account_id=$1 AND change_hash=$2")
                            .bind(a).bind(&hash).fetch_one(&mut *$tx).await?;
                        if source.is_none() || prior.and_then(|s| serde_json::from_str::<Value>(&s).ok()).as_ref() == spans {
                            break;
                        }
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = &stored {
                    sqlx::query("ROLLBACK TO SAVEPOINT message_version").execute(&mut *$tx).await?;
                    ta_say::say!(
                        Warn,
                        "db.adapter",
                        "Could not record a message version ({e}); the message keeps its old text"
                    );
                }
                sqlx::query("RELEASE SAVEPOINT message_version").execute(&mut *$tx).await?;
                if stored.is_ok() {
                    // A partial rich tree must never erase the archived caption. A
                    // complete one is the caption, as 9.14.2's _apply_edit takes it.
                    let rendered;
                    let caption = match &m.rich_message {
                        Some(tree @ e::RichMessage::Message(r)) if m.message.is_empty() && !r.part => {
                            let tree = ta_capture::rich_message(tree);
                            let (whole, spans) = ta_messages::render_rich_message(&tree);
                            data["entities"] = spans.into();
                            data["rich_message"] = tree;
                            rendered = whole;
                            Some(rendered.as_str())
                        }
                        Some(_) if m.message.is_empty() => text.as_deref(),
                        _ => {
                            data["entities"] = entities(m);
                            data.as_object_mut().unwrap().remove("rich_message");
                            Some(m.message.as_str())
                        }
                    };
                    clean::json(pg, &mut data);
                    let caption = caption.map(|s| clean::text(pg, s, usize::MAX));
                    sqlx::query("UPDATE messages SET text=$4,edit_date=$5,edit_hide=$6,raw_data=$7
                                 WHERE account_id=$1 AND chat_id=$2 AND id=$3")
                        .bind(a).bind(c).bind(i).bind(caption.as_deref()).bind(edit).bind(i32::from(m.edit_hide))
                        .bind(data.to_string()).execute(&mut *$tx).await?;
                }
                $tx.commit().await?;
                row.id = new_id;
            }};
        }
        match self.db {
            Database::Sqlite(pool) => {
                let mut tx = ta_db::begin_write(pool).await?;
                apply!(tx);
            }
            Database::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                    .bind(a)
                    .fetch_one(&mut *tx)
                    .await?;
                sqlx::query("SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 FOR UPDATE")
                    .bind(a).bind(c).bind(i).fetch_optional(&mut *tx).await?;
                apply!(tx);
            }
        }
        row.attempts = 0;
        row.file = Some(next_file);
        row.name = None;
        row.path = None;
        row.hash = None;
        row.size = None;
        Ok(true)
    }
}

fn cdn(scope: &AccountScopedConfig<'_>) -> Option<Options> {
    let mut opts = Options::new(i32::try_from(scope.account.api_id?).ok()?);
    opts.device_model
        .clone_from(&scope.base.telegram_device_model);
    if let Some(proxy) = &scope.base.telegram_proxy {
        opts = opts.with_proxy(proxy).ok()?;
    }
    Some(opts)
}

pub(super) fn parallel(cfg: &MediaConfig) -> Option<Parallel> {
    cfg.parallel_download_enabled.then(|| Parallel {
        min_bytes: cfg.get_parallel_download_min_size_bytes() as u64,
        requests: cfg.parallel_download_connections as usize,
        part_bytes: cfg.get_parallel_download_part_size_bytes() as i32,
    })
}

impl Pass<'_> {
    async fn transfer(
        &self,
        source: &impl Transfer,
        scope: &AccountScopedConfig<'_>,
        row: &Item,
        live: &Live,
        path: &Path,
    ) -> ta_telegram::Result<()> {
        let mut said = false;
        let done = self
            .attempts(source, scope, row, live, path, &mut said)
            .await;
        done.inspect_err(|e| {
            if !said {
                ta_capture::download_failed(e);
            }
        })
    }

    /// `said`: the last attempt has its lines.
    async fn attempts(
        &self,
        source: &impl Transfer,
        scope: &AccountScopedConfig<'_>,
        row: &Item,
        live: &Live,
        path: &Path,
        said: &mut bool,
    ) -> ta_telegram::Result<()> {
        let policy = &self.cfg.media;
        let cdn = cdn(scope);
        let options = DownloadOptions {
            cdn: cdn.as_ref(),
            parallel: parallel(policy),
        };
        let mut fresh;
        let mut request = &live.file.download;
        let tries = self.refresh.max_attempts;
        let limit = download_limit(policy);
        let ids = [row.message];
        let inside = policy.media_flood_sleep_threshold;
        for attempt in 1..=tries {
            *said = false;
            let save = || timed(limit, source.save(request, path, &options));
            match waited(inside, "_fetch_media_bytes_bounded", save).await {
                Ok(Some(FileOutcome::Saved { bytes })) if bytes == live.size as u64 => {
                    return Ok(());
                }
                Ok(None) => {
                    ta_capture::timed_out(policy.download_timeout_seconds, attempt, tries);
                    *said = true;
                }
                Err(Error::Short) => {
                    ta_capture::stopped_early(attempt, tries);
                    *said = true;
                }
                Err(Error::Size) => {}
                Err(error) if attempt < tries && ta_capture::refreshable(&error) => {
                    // A refresh that misses its deadline, fails on Telegram's
                    // side or finds no message keeps the current reference,
                    // and the file is tried again within the same attempts,
                    // as 9.x does (telegram_backup.py:4913-4918, :5004-5019).
                    let refreshed = 'refresh: {
                        let lookup = || source.lookup(row.chat, &ids);
                        let reply = waited(0, "_get_messages_once", || {
                            timed(Some(self.refresh.timeout), lookup())
                        })
                        .await;
                        let mut reply = match reply {
                            Ok(Some(reply)) => reply,
                            Ok(None) => break 'refresh None,
                            Err(e) if super::refresh_passes(&e) => {
                                break 'refresh None;
                            }
                            Err(e) => return Err(e),
                        };
                        let Some(m) = reply.remove(&row.message).flatten() else {
                            break 'refresh None;
                        };
                        let next = observe(scope, policy, row, &m).ok_or(Error::RefreshFile)?;
                        if m.id != row.message
                            || !next.file.same_file(&live.file)
                            || next.size != live.size
                            || next.reason.is_some()
                        {
                            return Err(Error::RefreshFile);
                        }
                        Some(next)
                    };
                    ta_capture::refreshed(refreshed.is_some(), attempt, tries);
                    if let Some(next) = refreshed {
                        fresh = next;
                        request = &fresh.file.download;
                    }
                    // 9.x waits after a location error, never after an
                    // expired reference (telegram_backup.py:5064-5065).
                    if error.is_media_location() {
                        tokio::time::sleep(self.refresh.location_wait(attempt - 1)).await;
                    }
                }
                // Exhausted retries are a transfer failure, as in 9.x, also
                // when no refresh found the message. A changed attachment
                // above is not.
                Err(error) if ta_capture::refreshable(&error) => {
                    ta_capture::unavailable(&error, tries);
                    *said = true;
                    return Err(Error::Size);
                }
                Err(err) => return Err(err),
                Ok(Some(_)) => return Err(Error::Size),
            }
        }
        Err(Error::Size)
    }

    // The publisher owns the private directory and can satisfy the request
    // locally. Dropping the async half closes the channel, aborting publication.
    async fn publish(
        &self,
        source: &impl Transfer,
        scope: &AccountScopedConfig<'_>,
        row: &Item,
        live: &Live,
    ) -> ta_telegram::Result<StoredFile> {
        let (send_path, receive_path) = oneshot::channel();
        let (finish, completion) = oneshot::channel();
        let db = self.db.clone();
        let (account, chat) = (i64::from(self.account), row.chat);
        let root = std::path::absolute(&self.cfg.media_path)
            .map_err(Error::from)
            .inspect_err(ta_capture::download_failed)?;
        let deduplicate = self.cfg.deduplicate_media;
        let mut name = live.name.clone();
        let size = live.size as u64;
        let old = row.path.clone();
        let hash = row.hash.clone().filter(|h| !h.is_empty());
        let (account_id, id, file) = (self.account, row.id.clone(), row.file.clone());
        let worker = tokio::task::spawn_blocking(move || {
            use ta_media::layout::{SHARED, broken_shared_link_target, resolve_stored_media_path};
            if let Some(path) = old
                .as_deref()
                .and_then(|p| resolve_stored_media_path(&root, Path::new(p)))
                && path.parent() == Some(root.join(chat.to_string()).as_path())
                // Keep the original basename even when Telegram now suggests
                // another one. The publisher checks the actual shared target
                // and requires a strict prefix before replacing either file.
                && (broken_shared_link_target(&path, &root.join(SHARED)).is_some()
                    || path.metadata().is_ok_and(|m| m.is_file() && m.len() < size))
                && let Some(original) = path.file_name().and_then(|n| n.to_str())
            {
                // A record of another attachment can name the same file. Its
                // bytes stay as they are, and this one publishes beside it.
                if !tokio::runtime::Handle::current().block_on(shared_with_another(
                    &db,
                    account_id,
                    &id,
                    file.as_deref(),
                    old.as_deref(),
                    [
                        hash.clone(),
                        ta_media::atomic::compute_file_hash(&path).ok(),
                    ],
                )) {
                    name = original.to_owned();
                } else if path.with_file_name(&name).symlink_metadata().is_ok() {
                    // The live name is taken, often by that shared file, and
                    // the publisher would extend a short file found there. The
                    // alternate depends only on this record, so a retry finds
                    // its own file again.
                    let tag = hex::encode(Sha256::digest(format!("{account_id}:{id}")));
                    name = download::kept_beside_name(&name, &tag).ok_or(Error::Size)?;
                }
            }
            let request = download::Download {
                account_id: account,
                chat_id: chat,
                name: &name,
                declared: DeclaredSize::Document(size),
                deduplicate,
            };
            let outcome = download::store_download(
                &root,
                request,
                |path| {
                    send_path
                        .send(path.to_owned())
                        .map_err(|_| io::ErrorKind::Interrupted)?;
                    if !matches!(completion.blocking_recv(), Ok(true)) {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if path.metadata()?.len() != size {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if let Some(expected) = &hash
                        && ta_media::atomic::compute_file_hash(path)? != *expected
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    Ok(None)
                },
                |a, digest| {
                    tokio::runtime::Handle::current()
                        .block_on(ta_media_db::find_media_by_content_hash(&db, a, digest))
                        .ok()
                        .flatten()
                },
            );
            match outcome {
                Ok(DownloadOutcome::Stored(file))
                    if file.size == size && (hash.is_none() || file.content_hash == hash) =>
                {
                    Ok(file)
                }
                Err(download::DownloadError::Io(kind)) => Err(Error::File(kind.into())),
                Err(download::DownloadError::Denied(e)) => Err(Error::File(e.into())),
                _ => Err(Error::Size),
            }
        });
        let result = if let Ok(path) = receive_path.await {
            self.transfer(source, scope, row, live, &path).await
        } else {
            Ok(())
        };
        let _ = finish.send(result.is_ok());
        let published = worker.await.map_err(|_| Error::Stopped)?;
        result?;
        match published.as_ref().map(|file| &file.publication) {
            Ok(download::Publication::KeptBeside) => ta_say::say!(
                Warn,
                "telegram_backup",
                "Kept a new download beside a cut-short media file whose bytes differ from it"
            ),
            Ok(download::Publication::Extended) => ta_say::say!(
                Info,
                "telegram_backup",
                "Replaced a media file whose earlier download had stopped early"
            ),
            Err(e) => ta_capture::download_failed(e),
            _ => {}
        }
        published
    }

    /// The 320 px still for the viewer, as 9.x's retry pass saves it through
    /// _process_media (telegram_backup.py:3052 and :5537-5549). Telegram's
    /// own thumbnail comes first for a video. Best effort: the row is done.
    async fn still(&self, source: &impl Transfer, live: &Live, path: &Path) {
        let Ok(root) = std::path::absolute(&self.cfg.media_path) else {
            return;
        };
        let telegram = async {
            let thumb = live.file.thumb.as_ref()?;
            let temp = tempfile::tempdir().ok()?;
            let staged = temp.path().join("thumb");
            match source
                .save(thumb, &staged, &DownloadOptions::default())
                .await
            {
                Ok(FileOutcome::Saved { bytes }) if Some(bytes) == thumb.expected_bytes => {}
                _ => return None,
            }
            let bytes = tokio::fs::read(&staged).await.ok()?;
            (Some(bytes.len() as u64) == thumb.expected_bytes).then_some(bytes)
        };
        let cache = self.cfg.thumbnail_cache.as_deref();
        ta_thumbnails::still::pregenerate(&root, cache, path, telegram).await;
    }

    // A concurrent edit may have re-keyed the row during transfer. Only
    // complete the matching retained version, never recreate the old ID.
    async fn complete(&self, row: &Item, stored: StoredFile) -> ta_backup::Result<bool> {
        let path = stored.path.to_str().ok_or(ArchiveError::Storage)?;
        let name = stored
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(ArchiveError::Storage)?;
        macro_rules! finish {
            ($table:literal, $key:literal) => {
                execute!(self.db, concat!("UPDATE ", $table,
                    " SET downloaded=1,download_date=CURRENT_TIMESTAMP,file_path=$6,file_name=$7,
                     file_size=$8,content_hash=$9,skip_reason=NULL
                     WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND ", $key, "=$4
                     AND telegram_file_id=$5 AND downloaded=0 AND skip_reason IS NULL
                     AND file_path IS NOT DISTINCT FROM $10 AND content_hash IS NOT DISTINCT FROM $11"),
                    self.account, row.chat, i64::from(row.message), &row.id, &row.file,
                    path, name, stored.size as i64, &stored.content_hash, &row.path, &row.hash)?
            };
        }
        Ok(finish!("media", "id") == 1 || finish!("media_versions", "media_id") == 1)
    }
}

impl Pass<'_> {
    async fn process(
        &self,
        source: &impl Transfer,
        scope: &AccountScopedConfig<'_>,
        row: &mut Item,
        m: &t::Message,
        report: &mut Report,
    ) -> Result<(), CaptureError> {
        let policy = &self.cfg.media;
        let topic = match &m.reply_to {
            Some(e::MessageReplyHeader::Header(h)) if h.forum_topic => {
                h.reply_to_top_id.or(h.reply_to_msg_id).map(i64::from)
            }
            _ => None,
        };
        if self.cfg.should_skip_topic(row.chat, topic)
            || (!policy.download_youtube_videos && m.media.as_ref().is_some_and(youtube))
        {
            report.skipped += 1;
            return Ok(());
        }
        let Some(mut live) = observe(scope, policy, row, m) else {
            self.charge(row).await?;
            report.skipped += 1;
            return Ok(());
        };
        let pg = self.db.is_postgres();
        clean::fix(pg, &mut live.name, 255);
        clean::fix(pg, &mut live.mime, 100);
        let file = live.file.id.to_string();
        let message = i64::from(row.message);
        type Canonical = (String, i32, Option<String>, Option<String>);
        let canonical: Option<Canonical> = rows!(self.db,
            fetch_optional, "SELECT id,downloaded,telegram_file_id,file_name FROM media
             WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 ORDER BY downloaded DESC,id LIMIT 1",
            self.account, row.chat, message).map_err(ArchiveError::from)?;
        let Some((id, saved, current, name)) = canonical else {
            return Ok(());
        };
        if id != row.id {
            // Only a successful canonical row makes its old pending twin
            // redundant. Never unlink a file or delete a different attachment.
            if saved == 1
                && ta_messages::stored_media_file_id(current.as_deref(), name.as_deref())
                    .is_none_or(|f| f == file)
                && row
                    .file
                    .as_deref()
                    .is_none_or(|f| f.is_empty() || f == file)
            {
                report.twins += execute!(self.db,
                    "DELETE FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4
                     AND downloaded=0 AND telegram_file_id IS NOT DISTINCT FROM $5
                     AND EXISTS (SELECT 1 FROM media twin WHERE twin.account_id=$1 AND twin.chat_id=$2
                         AND twin.message_id=$3 AND twin.id=$6 AND twin.downloaded=1
                         AND twin.telegram_file_id IS NOT DISTINCT FROM $7)",
                     self.account, row.chat, message, &row.id, &row.file, id, current)
                    .map_err(ArchiveError::from)?;
            }
            return Ok(());
        }
        if saved != 0 || current != row.file || name != row.name {
            return Ok(());
        }
        let preview = row.kind == "webpage" && live.file.kind == "webpage";
        let stored = ta_messages::stored_media_file_id(current.as_deref(), name.as_deref());
        // A filename prefix alone is a guess on an unedited message.
        // Once versioning is required, a failed save always blocks the write.
        if !preview
            && let Some(old) = stored.filter(|&f| f != file)
            && (m.edit_date.is_some() || current.as_deref().is_some_and(|f| !f.is_empty()))
            && !self.replace(row, old, m, &live).await?
        {
            self.charge(row).await?;
            report.skipped += 1;
            return Ok(());
        }
        let refresh = preview && stored.is_some_and(|old| old != file);
        // Older releases sized and hashed incomplete files. Invalidate the
        // stale hash together with the size update so an interrupted attempt
        // cannot leave the next sweep trusting it against the new size.
        let discard_hash = refresh || row.size != Some(live.size);
        let changed = execute!(self.db,
            "UPDATE media SET type=$5,telegram_file_id=$6,file_name=$7,mime_type=$8,file_size=$9,
             width=$10,height=$11,duration=$12,skip_reason=$13,
             file_path=CASE WHEN $14=1 THEN NULL ELSE file_path END,
             content_hash=CASE WHEN $20=1 THEN NULL ELSE content_hash END
             WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4 AND downloaded=0
             AND skip_reason IS NULL AND download_attempts=$15 AND telegram_file_id IS NOT DISTINCT FROM $16
             AND file_name IS NOT DISTINCT FROM $17 AND file_path IS NOT DISTINCT FROM $18
             AND content_hash IS NOT DISTINCT FROM $19 AND file_size IS NOT DISTINCT FROM $21",
            self.account, row.chat, message, &row.id, live.file.kind, &file, &live.name, &live.mime, live.size,
            live.width, live.height, live.duration, live.reason, i32::from(refresh), row.attempts,
            &row.file, &row.name, &row.path, &row.hash, i32::from(discard_hash), row.size).map_err(ArchiveError::from)?;
        if changed == 0 || live.reason.is_some() {
            report.skipped += 1;
            return Ok(());
        }
        row.file = Some(file);
        if refresh {
            row.path = None;
        }
        if discard_hash {
            row.hash = None;
        }
        match self.publish(source, scope, row, &live).await {
            Ok(stored) => {
                let path = stored.path.clone();
                report.downloaded += usize::from(self.complete(row, stored).await?);
                self.still(source, &live, &path).await;
            }
            Err(err) if stop(&err) => return Err(err.into()),
            Err(Error::RefreshFile) => report.skipped += 1,
            Err(_) => {
                self.charge(row).await?;
                report.failed += 1;
            }
        }
        Ok(())
    }

    async fn drain(&self, source: &impl Transfer, index: usize) -> Result<Report, CaptureError> {
        let mut report = Report::default();
        let mut chats = BTreeMap::<i64, BTreeMap<i32, Vec<Item>>>::new();
        let rows = self.queue(&mut report).await?;
        let pending = rows.len();
        for row in rows {
            chats
                .entry(row.chat)
                .or_default()
                .entry(row.message)
                .or_default()
                .push(row);
        }
        if report.capped != 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "{} media file(s) reached MEDIA_MAX_DOWNLOAD_ATTEMPTS ({}).",
                report.capped,
                self.cfg.media.max_media_download_attempts
            );
        }
        if chats.is_empty() {
            return Ok(report);
        }
        ta_say::say!(
            Info,
            "telegram_backup",
            "Retrying {pending} pending media downloads..."
        );
        // DOWNLOAD_MEDIA controls new capture. Existing failures have their
        // own retry gate, including the account's normalized skip list.
        let mut mapping = self.cfg.clone();
        mapping.media.download_media = true;
        mapping.media.max_media_size_mb = 0;
        mapping.media.download_media_types.clear();
        mapping.media.download_document_mime_types.clear();
        let mut scope = mapping.for_account(index).ok_or(ArchiveError::Invalid)?;
        scope.filters.skip_media_chat_ids.clone_from(self.skip);
        'chats: for (chat, mut items) in chats {
            if self.skip.contains(&chat) {
                continue;
            }
            let ids: Vec<_> = items.keys().copied().collect();
            for batch in ids.chunks(100) {
                let replies = match waited(0, "get_messages", || source.lookup(chat, batch)).await {
                    Ok(replies) => replies,
                    Err(err) if stop(&err) => return Err(err.into()),
                    // As in 9.x (telegram_backup.py:3011-3017), it costs the
                    // rest of this chat, a long FloodWait too.
                    Err(err) => {
                        ta_say::say!(
                            Warn,
                            "telegram_backup",
                            "Cannot access chat for pending media retry: {}",
                            ta_capture::reason(&err)
                        );
                        report.failed += items.values().map(Vec::len).sum::<usize>();
                        continue 'chats;
                    }
                };
                for id in batch {
                    let mut group = items.remove(id).unwrap_or_default();
                    // As in 9.x (telegram_backup.py:3030-3037), a message that
                    // the reply does not hold costs an attempt. For one deleted
                    // in a private chat, Telegram does not name the chat.
                    let reply = replies.get(id).unwrap_or(&None);
                    // Resolve the lowest pending ID before its twins even
                    // when another row had fewer attempts.
                    group.sort_by(|left, right| left.id.cmp(&right.id));
                    let mut group = group.into_iter();
                    while let Some(mut row) = group.next() {
                        let done = match reply {
                            Some(m)
                                if m.id != *id
                                    || PeerId::from(&m.peer_id).bot_api_dialog_id()
                                        != Some(chat) =>
                            {
                                Ok(())
                            }
                            Some(m) if m.media.is_some() => {
                                self.process(source, &scope, &mut row, m, &mut report).await
                            }
                            _ => match self.charge(&row).await {
                                Ok(()) => {
                                    report.skipped += 1;
                                    Ok(())
                                }
                                Err(e) => Err(e.into()),
                            },
                        };
                        // A refused value costs its own row one attempt, as in 9.x
                        // (telegram_backup.py:3100-3103).
                        let done = match done {
                            Err(CaptureError::Archive(ArchiveError::Refused(code))) => {
                                let id = i64::from(*id);
                                let log = "telegram_archive.telegram_backup";
                                ta_backup::set_aside(log, "pending file", id, &code);
                                let charged = self.charge(&row).await;
                                report.failed += usize::from(charged.is_ok());
                                charged.map_err(CaptureError::from)
                            }
                            done => done,
                        };
                        // As in 9.x (telegram_backup.py:3105-3107), an archive error
                        // costs the rest of this chat, never the next one. Each
                        // row counts once, so the finished ones stay as they are.
                        if let Err(CaptureError::Archive(
                            e @ (ArchiveError::Database
                            | ArchiveError::Refused(_)
                            | ArchiveError::Locked
                            | ArchiveError::Storage
                            | ArchiveError::Io(_)
                            | ArchiveError::Denied(_)),
                        )) = done
                        {
                            ta_say::say!(
                                Error,
                                "telegram_backup",
                                "Error retrying pending media for chat: {e}"
                            );
                            let rest = items.values().map(Vec::len).sum::<usize>();
                            report.failed += 1 + group.len() + rest;
                            continue 'chats;
                        }
                        done?;
                    }
                }
            }
        }
        Ok(report)
    }
}

pub(super) async fn run(
    db: &Database,
    reader: &impl Transfer,
    cfg: &Config,
    index: usize,
    account: i32,
    skip: &Ids,
) -> Result<usize, CaptureError> {
    let pass = Pass {
        db,
        account,
        cfg,
        skip,
        refresh: RefreshPolicy::from_env(),
    };
    let r = pass.drain(reader, index).await?;
    if r.oversize + r.filtered + r.cleared > 0 {
        ta_say::say!(
            Info,
            "telegram_backup",
            "Media skip reasons changed: {} oversize, {} filtered, {} cleared.",
            r.oversize,
            r.filtered,
            r.cleared
        );
    }
    if r.downloaded + r.failed + r.skipped > 0 || r.twins > 0 {
        ta_say::say!(
            Info,
            "telegram_backup",
            "Pending media retry: {} downloaded, {} skipped, {} failed, {} duplicate row(s) removed.",
            r.downloaded,
            r.skipped,
            r.failed,
            r.twins
        );
    }
    Ok(r.downloaded)
}
