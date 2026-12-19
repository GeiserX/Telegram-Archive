// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Database, Error, Failure, HandlerResult, Ids, Source, database_error, e, emoji, rows, t,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write, path::PathBuf, time::Duration};
use ta_media::integrity::visible_media_root;
use ta_messages::{MAP_PREVIEW_TYPES, is_map_preview_name, payload_has_point};
use ta_telegram::{Backup, Retry};

mod maps;
mod payload;

#[derive(Default)]
struct Counts {
    filled: usize,
    present: usize,
    missing: usize,
}

#[derive(Default)]
pub(super) struct Report {
    kinds: BTreeMap<String, Counts>,
    hidden: usize,
    shown: usize,
    date_changed: usize,
    already_filled: usize,
    edits_missing: usize,
    chats: usize,
    unavailable: usize,
    cleared: usize,
    kept: usize,
    recovered: usize,
    saved: usize,
    not_served: usize,
    no_point: usize,
    deferred: usize,
    map_errors: usize,
    emoji: emoji::Counts,
    errors: usize,
    pub flood: Option<u32>,
}

impl Report {
    pub fn render(&self, out: &mut dyn Write, apply: bool) -> HandlerResult {
        let prefix = if apply { "" } else { "[DRY RUN] " };
        writeln!(out, "\n{prefix}Details backfill complete:")?;
        writeln!(
            out,
            "  {:<10}{:>8}{:>15}{:>12}",
            "Kind", "Filled", "Already there", "Not served"
        )?;
        for (kind, n) in &self.kinds {
            writeln!(
                out,
                "  {kind:<10}{:>8}{:>15}{:>12}",
                n.filled, n.present, n.missing
            )?;
        }
        for (label, n) in [
            ("Edit flags filled, hidden", self.hidden),
            ("Edit flags filled, shown", self.shown),
            ("Edits with a later edit time", self.date_changed),
            ("Edit flags filled meanwhile", self.already_filled),
            ("Edits not served", self.edits_missing),
            ("Chats scanned", self.chats),
            ("Chats Telegram no longer serves", self.unavailable),
            ("Leftover paths cleared", self.cleared),
            ("Leftover paths kept", self.kept),
            ("Contacts read from vCard files", self.recovered),
            ("Map pictures saved", self.saved),
            ("Map pictures not served", self.not_served),
            ("Map pictures with no point", self.no_point),
            ("Map pictures deferred", self.deferred),
            ("Custom emoji collected", self.emoji.collected),
            ("Custom emoji saved", self.emoji.saved),
            ("Custom emoji unavailable", self.emoji.unavailable),
            ("Custom emoji deferred", self.emoji.deferred),
        ] {
            writeln!(out, "  {:<33}{n}", format!("{label}:"))?;
        }
        if self.map_errors > 0 {
            writeln!(
                out,
                "  Map picture errors (run again):  {}",
                self.map_errors
            )?;
        }
        if self.errors > 0 {
            writeln!(out, "  Errors (run again to retry):     {}", self.errors)?;
        }
        if let Some(wait) = self.flood {
            writeln!(
                out,
                "Stopped after a FloodWait of {wait} s. The rest stays on the work list: run again later."
            )?;
        }
        if !apply {
            writeln!(
                out,
                "Nothing was written. Run again with --apply to write these changes."
            )?;
        }
        Ok(())
    }
}

struct Pass<'a> {
    db: &'a Database,
    account: i32,
    apply: bool,
    root: Option<PathBuf>,
    // MEDIA_PATH as configured. Rows name a picture below it, as 9.x's
    // os.path.join(MEDIA_PATH, chat) does; `root` is the resolved folder.
    media: PathBuf,
    download: bool,
    skip: Ids,
    attempts: usize,
    requested: bool,
    report: &'a mut Report,
}

struct Item {
    id: String,
    kind: String,
    path: Option<String>,
    name: Option<String>,
    map: bool,
}

struct Work {
    raw: Option<String>,
    data: Value,
    edit: Option<String>,
    items: Vec<Item>,
}

type Fields = (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

impl Pass<'_> {
    // Page by message, not attachment, so twins and edit flags share a
    // single Telegram read. Release the connection before fetching anything.
    async fn page(&mut self, chat: i64, after: i64) -> HandlerResult<(i64, BTreeMap<i32, Work>)> {
        let rows: Vec<Fields> = rows!(self.db, fetch_all,
            "WITH candidates AS (
                SELECT m.id,m.raw_data,CASE WHEN m.edit_hide IS NULL AND m.is_deleted=0
                    AND NOT EXISTS (SELECT 1 FROM message_versions v WHERE v.account_id=m.account_id
                        AND v.chat_id=m.chat_id AND v.message_id=m.id)
                    THEN CAST(m.edit_date AS TEXT) END AS edit
                FROM messages m WHERE m.account_id=$1 AND m.chat_id=$2 AND m.id>$3 AND m.id<=2147483647
                AND ((m.edit_date IS NOT NULL AND m.edit_hide IS NULL AND m.is_deleted=0)
                    OR EXISTS (SELECT 1 FROM media a WHERE a.account_id=$1 AND a.chat_id=$2 AND a.message_id=m.id
                        AND a.type IN ('contact','geo','geo_live','poll','venue')))
                ORDER BY m.id LIMIT 100)
             SELECT c.id,c.raw_data,c.edit,a.id,a.type,a.file_path,a.file_name,a.skip_reason FROM candidates c
             LEFT JOIN media a ON a.account_id=$1 AND a.chat_id=$2 AND a.message_id=c.id
                AND a.type IN ('contact','geo','geo_live','poll','venue') ORDER BY c.id,a.id",
            self.account, chat, after).map_err(database_error)?;
        let mut page = BTreeMap::new();
        let mut last = after;
        for (id, raw, edit, key, kind, path, name, reason) in rows {
            last = id;
            let work = page.entry(id as i32).or_insert_with(|| {
                let data = match raw.as_deref() {
                    None | Some("") => json!({}),
                    Some(raw) => serde_json::from_str(raw).unwrap_or(Value::Null),
                };
                Work {
                    raw,
                    data,
                    edit,
                    items: Vec::new(),
                }
            });
            let (Some(key), Some(kind)) = (key, kind) else {
                continue;
            };
            if !work.data.is_object() {
                continue;
            }
            let present = work.data.get(&kind).is_some();
            let picture = name.as_deref().is_some_and(is_map_preview_name);
            let path = path.filter(|p| !p.is_empty() && !picture);
            let wanted = MAP_PREVIEW_TYPES.contains(&kind.as_str())
                && !picture
                && reason.as_deref() != Some(ta_messages::MAP_NOT_SERVED_REASON)
                && (!present || payload_has_point(&work.data[&kind]));
            if wanted && present && self.root.is_none() {
                self.report.deferred += 1;
            }
            let mut map =
                wanted && self.download && self.root.is_some() && !self.skip.contains(&chat);
            if map && self.attempts >= 500 {
                self.report.deferred += 1;
                map = false;
            }
            if present && path.is_none() && !map {
                continue;
            }
            work.items.push(Item {
                id: key,
                kind,
                path,
                name,
                map,
            });
        }
        page.retain(|_, w| w.edit.is_some() || !w.items.is_empty());
        Ok((last, page))
    }

    async fn scan(
        &mut self,
        chat_id: Option<i64>,
        source: &(impl Source + maps::Maps),
    ) -> HandlerResult {
        let chats: Vec<(i64,)> = rows!(self.db, fetch_all,
            "SELECT id FROM chats WHERE account_id=$1 AND (CAST($2 AS BIGINT) IS NULL OR id=$2) ORDER BY id",
            self.account, chat_id).map_err(database_error)?;
        for (chat,) in chats {
            let mut after = 0;
            let mut scanned = false;
            let mut refused = false;
            loop {
                let (last, page) = self.page(chat, after).await?;
                if last == after {
                    break;
                }
                after = last;
                if page.is_empty() {
                    continue;
                }
                if !scanned {
                    self.report.chats += 1;
                    scanned = true;
                }
                let ids: Vec<_> = page
                    .iter()
                    .filter(|(_, w)| {
                        w.edit.is_some()
                            || w.items
                                .iter()
                                .any(|item| item.map || w.data.get(&item.kind).is_none())
                    })
                    .map(|(&id, _)| id)
                    .collect();
                let mut replies = BTreeMap::new();
                if !ids.is_empty() && !refused {
                    if self.requested {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    self.requested = true;
                    match source.lookup(chat, &ids).await {
                        Ok(found) => replies = found,
                        Err(Error::Flood { seconds, .. }) => {
                            self.report.flood = Some(seconds.max(1));
                            return Ok(());
                        }
                        Err(Error::Rpc { name, .. })
                            if matches!(
                                name.as_str(),
                                "CHANNEL_PRIVATE" | "CHAT_ADMIN_REQUIRED"
                            ) =>
                        {
                            self.report.unavailable += 1;
                            refused = true;
                        }
                        Err(_) => {
                            self.report.errors += 1;
                            continue;
                        }
                    }
                }
                for (id, mut work) in page {
                    if !refused && ids.binary_search(&id).is_ok() && !replies.contains_key(&id) {
                        self.report.errors += 1;
                        continue;
                    }
                    let msg = replies.get(&id).and_then(Option::as_ref);
                    let id = i64::from(id);
                    if let Some(date) = work.edit.take() {
                        self.edit(chat, id, &date, msg).await?;
                    }
                    for item in std::mem::take(&mut work.items) {
                        self.fill(chat, id, &mut work, &item, msg, refused, source)
                            .await?;
                        if self.report.flood.is_some() {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn edit(
        &mut self,
        chat: i64,
        id: i64,
        date: &str,
        msg: Option<&t::Message>,
    ) -> HandlerResult {
        let Some(msg) = msg else {
            self.report.edits_missing += 1;
            return Ok(());
        };
        let remote = msg
            .edit_date
            .and_then(|s| chrono::DateTime::from_timestamp(i64::from(s), 0))
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S").to_string());
        if remote.is_none() || remote != ta_messages::parse_utc_timestamp(date) {
            self.report.date_changed += 1;
            return Ok(());
        }
        let changed = !self.apply || execute!(self.db,
            "UPDATE messages SET edit_hide=$4 WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND edit_hide IS NULL
             AND CAST(edit_date AS TEXT)=$5 AND is_deleted=0 AND NOT EXISTS
             (SELECT 1 FROM message_versions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3)",
            self.account, chat, id, i32::from(msg.edit_hide), date).map_err(database_error)? == 1;
        if !changed {
            self.report.already_filled += 1;
        } else if msg.edit_hide {
            self.report.hidden += 1;
        } else {
            self.report.shown += 1;
        }
        Ok(())
    }

    async fn add(
        &self,
        chat: i64,
        id: i64,
        work: &mut Work,
        kind: &str,
        value: Value,
    ) -> HandlerResult<bool> {
        let mut data = work.data.clone();
        data[kind] = value;
        let next = data.to_string();
        if self.apply
            && execute!(
                self.db,
                "UPDATE messages SET raw_data=$4 WHERE account_id=$1 AND chat_id=$2 AND id=$3
             AND raw_data IS NOT DISTINCT FROM $5",
                self.account,
                chat,
                id,
                &next,
                &work.raw
            )
            .map_err(database_error)?
                != 1
        {
            return Ok(false);
        }
        work.data = data;
        work.raw = Some(next);
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn fill(
        &mut self,
        chat: i64,
        id: i64,
        work: &mut Work,
        item: &Item,
        msg: Option<&t::Message>,
        refused: bool,
        source: &impl maps::Maps,
    ) -> HandlerResult {
        let kind = &item.kind;
        let incoming = msg
            .and_then(payload::extract)
            .filter(|(key, _)| *key == kind);
        let present = work.data.get(kind).is_some();
        if present && item.path.is_some() {
            self.report.kinds.entry(kind.clone()).or_default().present += 1;
        } else if !present {
            if let Some((_, value)) = incoming.as_ref() {
                if !self.add(chat, id, work, kind, value.clone()).await? {
                    self.report.errors += 1;
                    return Ok(());
                }
                self.report.kinds.entry(kind.clone()).or_default().filled += 1;
            } else {
                self.report.kinds.entry(kind.clone()).or_default().missing += 1;
            }
        }
        // As 9.14.2: a chat Telegram refused is counted, and its maps stay
        // pending for a run that can read it again. No marker is written.
        if item.map && refused && work.data.get(kind).is_some() {
            self.report.not_served += 1;
        } else if item.map && work.data.get(kind).is_some() {
            let point = msg
                .and_then(|m| m.media.as_ref())
                .and_then(payload::geo)
                .filter(|p| p.access_hash != 0 && p.lat.abs() <= 90.0 && p.long.abs() <= 180.0);
            if self
                .map(chat, item, source, incoming.is_some(), point)
                .await?
            {
                self.report.cleared += usize::from(item.path.is_some());
                return Ok(());
            }
        }
        let Some(path) = &item.path else {
            return Ok(());
        };
        let decision = payload::leftover(
            self.root.as_deref(),
            path,
            kind,
            work.data.get(kind).is_some(),
        );
        match decision {
            None => {
                self.report.kept += 1;
                return Ok(());
            }
            Some(payload::Leftover::Recover(value)) => {
                if !self.add(chat, id, work, kind, value).await? {
                    self.report.kept += 1;
                    return Ok(());
                }
                self.report.recovered += 1;
            }
            Some(payload::Leftover::Clear) => (),
        }
        if !self.apply || execute!(self.db,
            "UPDATE media SET file_path=NULL,file_name=NULL,download_date=NULL,downloaded=0
             WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND type=$4 AND file_path=$5 AND message_id=$6",
            self.account, chat, &item.id, kind, path, id).map_err(database_error)? == 1 {
            self.report.cleared += 1;
        }
        Ok(())
    }

    async fn map(
        &mut self,
        chat: i64,
        item: &Item,
        source: &impl maps::Maps,
        served: bool,
        point: Option<&t::GeoPoint>,
    ) -> HandlerResult<bool> {
        if !served {
            self.report.not_served += 1;
        } else if let Some(point) = point {
            if self.attempts >= 500 {
                self.report.deferred += 1;
                return Ok(false);
            }
            self.attempts += 1;
            if !self.apply {
                self.report.saved += 1;
                return Ok(true);
            }
            if self.attempts > 1 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let Some(root) = self.root.as_deref() else {
                return Ok(false);
            };
            match maps::fetch(source, root, chat, point).await {
                Ok(pic) => {
                    let stored = pic
                        .path
                        .file_name()
                        .map(|name| self.media.join(chat.to_string()).join(name));
                    let stored = stored.as_deref().and_then(|p| p.to_str());
                    let changed = execute!(self.db,
                        "UPDATE media SET file_name=$6,file_path=$7,file_size=$8,mime_type=$9,width=640,height=480,
                         downloaded=1,download_date=CURRENT_TIMESTAMP,skip_reason=NULL WHERE account_id=$1 AND chat_id=$2
                         AND id=$3 AND type=$4 AND file_name IS NOT DISTINCT FROM $5 AND COALESCE(file_path,'')=COALESCE($10,'')",
                        self.account, chat, &item.id, &item.kind, &item.name, pic.path.file_name().and_then(|s|s.to_str()),
                        stored.ok_or_else(||Failure::failed("Invalid map path."))?, pic.size, pic.mime, &item.path)
                        .map_err(database_error)?;
                    self.report.saved += changed as usize;
                    return Ok(changed == 1);
                }
                Err(Error::Flood { seconds, .. }) => {
                    self.report.flood = Some(seconds.max(1));
                    return Ok(false);
                }
                Err(Error::Rpc { name, .. })
                    if matches!(name.as_str(), "LOCATION_INVALID" | "WEBFILE_NOT_AVAILABLE") =>
                {
                    self.report.not_served += 1
                }
                Err(_) => {
                    self.report.map_errors += 1;
                    return Ok(false);
                }
            }
        } else {
            self.report.no_point += 1;
        }
        if self.apply {
            execute!(self.db, "UPDATE media SET skip_reason='map_not_served' WHERE account_id=$1 AND chat_id=$2 AND id=$3
                AND type=$4 AND file_name IS NOT DISTINCT FROM $5 AND COALESCE(file_path,'')=COALESCE($6,'')",
                self.account, chat, &item.id, &item.kind, &item.name, &item.path).map_err(database_error)?;
        }
        Ok(false)
    }
}

pub(super) async fn run(
    db: &Database,
    account: i32,
    chat: Option<i64>,
    source: Backup<'_>,
    scope: ta_config::AccountScopedConfig<'_>,
    apply: bool,
    report: &mut Report,
) -> HandlerResult {
    let cfg = scope.base;
    let root = visible_media_root(&cfg.media_path);
    let skip = super::skipped(db, account, scope.filters.skip_media_chat_ids)
        .await
        .map_err(database_error)?;
    let source = source.with_retry(Retry {
        retries: 1,
        max_wait: Duration::from_secs(cfg.media.media_flood_sleep_threshold.max(0) as u64),
        ..Retry::from_env()
    });
    Pass {
        db,
        account,
        apply,
        root: root.clone(),
        media: std::path::absolute(&cfg.media_path)
            .map_err(|_| Failure::failed("Invalid media path."))?,
        download: cfg.media.download_media,
        skip,
        attempts: 0,
        requested: false,
        report,
    }
    .scan(
        chat,
        &super::Reader::new(source, cfg.whitelist_resolve_dialog_limit),
    )
    .await?;
    let mut counts = emoji::prepare(db, account, chat, apply)
        .await
        .map_err(database_error)?;
    if apply
        && report.flood.is_none()
        && let Some(root) = root
    {
        counts = emoji::Counts {
            collected: counts.collected,
            ..emoji::drain(db, &root, source)
                .await
                .map_err(|_| Failure::failed("Custom emoji backfill failed."))?
        };
        report.flood = counts.flood;
    }
    report.emoji.collected += counts.collected;
    report.emoji.saved += counts.saved;
    report.emoji.unavailable += counts.unavailable;
    report.emoji.deferred += counts.deferred;
    Ok(())
}

#[cfg(test)]
mod tests;
