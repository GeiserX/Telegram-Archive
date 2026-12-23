// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    Reader, e,
    pending::{Transfer, download_limit, filtered, parallel, timed, waited, youtube},
    rows,
};
use std::{fs::File, io};
use ta_capture::RefreshPolicy;
use ta_config::{Config, Ids, MediaConfig};
use ta_db::Database;
use ta_media::MediaRow;
use ta_media_db::{Fetch, VerifyReport};
use ta_telegram::{Download, DownloadOptions, Error, FileOutcome};
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

fn attachment(media: &e::MessageMedia, max: u64) -> Option<(i64, Download)> {
    let (photo, document, cover) = match media {
        e::MessageMedia::Photo(p) => (p.photo.as_ref(), None, None),
        e::MessageMedia::Document(d) => (None, d.document.as_ref(), None),
        e::MessageMedia::WebPage(w) => {
            let e::WebPage::Page(page) = &w.webpage else {
                return None;
            };
            ta_capture::preview_file(page)
        }
        _ => return None,
    };
    if let Some(e::Photo::Photo(p)) = photo {
        Some((p.id, Download::photo(p, max).ok()?))
    } else if let Some(e::Document::Document(d)) = document {
        let id = cover.unwrap_or(d.id);
        Some((id, Download::document(d, max).ok()?))
    } else {
        None
    }
}

/// The download settings exclude this attachment now. The archived row and its
/// file stay as they are.
fn excluded(cfg: &MediaConfig, row: &MediaRow, media: &e::MessageMedia) -> bool {
    let document = match media {
        e::MessageMedia::Document(d) => d.document.as_ref(),
        e::MessageMedia::WebPage(w) => match &w.webpage {
            e::WebPage::Page(page) => page.document.as_ref(),
            _ => None,
        },
        _ => None,
    };
    let document = match document {
        Some(e::Document::Document(d)) => Some(d),
        _ => None,
    };
    let name = document.and_then(|d| {
        d.attributes.iter().find_map(|a| match a {
            e::DocumentAttribute::Filename(f) => Some(f.file_name.as_str()),
            _ => None,
        })
    });
    let mime = document.map(|d| d.mime_type.as_str());
    (!cfg.download_youtube_videos && youtube(media)) || filtered(cfg, &row.kind, mime, name)
}

async fn matches_current(
    db: &Database,
    row: &MediaRow,
    message: i64,
    file_id: i64,
) -> Result<bool, sqlx::Error> {
    let current: Option<(Option<String>,)> = rows!(
        db,
        fetch_optional,
        "SELECT telegram_file_id FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
         AND id=$4 AND downloaded=1 AND file_path=$5 AND content_hash IS NOT DISTINCT FROM $6",
        row.key.account_id,
        row.chat_id,
        message,
        &row.key.id,
        row.file_path.as_deref().and_then(|p| p.to_str()),
        &row.content_hash
    )?;
    let Some((stored,)) = current else {
        return Ok(false);
    };
    // A hash is also strong evidence: the verifier checks the staged bytes
    // against it before publication. Size alone cannot disambiguate edits.
    Ok(
        ta_messages::stored_media_file_id(stored.as_deref(), row.file_name.as_deref())
            .map_or_else(|| row.hash().is_some(), |id| id == file_id.to_string()),
    )
}

struct Request {
    row: MediaRow,
    message: i64,
    reply: oneshot::Sender<Result<TempDir, Fetch>>,
}

// 9.14.2 re-downloads a verified file through `_process_media`
// (telegram_backup.py:2844), which reaches the download loop of the archive
// pass (:5416, :5471 -> :4962-4964). So MEDIA_REFRESH_MAX_ATTEMPTS bounds the
// attempts and MEDIA_REFRESH_TIMEOUT_SECONDS bounds each fetch of the message
// (:4898-4902).
async fn transfer(
    db: &Database,
    reader: &impl Transfer,
    cfg: &Config,
    refresh: &RefreshPolicy,
    row: &MediaRow,
    message: i64,
) -> ta_telegram::Result<Result<Fetched, Fetch>> {
    let Ok(id) = i32::try_from(message) else {
        return Ok(Err(Fetch::Unavailable));
    };
    let policy = &cfg.media;
    let limit = policy.get_max_media_size_bytes() as u64;
    // The reference of the last message read. A later refresh that misses its
    // deadline, fails on Telegram's side or finds no message keeps it, and the
    // file is tried again within the same attempts, as 9.x does
    // (telegram_backup.py:4913-4918, :5004-5019).
    let mut current: Option<Download> = None;
    // Telegram's own thumbnail of that same message's attachment.
    let mut thumb = None;
    let ids = [id];
    let time = download_limit(policy);
    let inside = policy.media_flood_sleep_threshold;
    for attempt in 0..refresh.max_attempts {
        let name = match current {
            None => "get_messages",
            Some(_) => "_get_messages_once",
        };
        let read = waited(0, name, || {
            timed(Some(refresh.timeout), reader.lookup(row.chat_id, &ids))
        })
        .await;
        let found = match read {
            Ok(Some(mut replies)) => Some(replies.remove(&id).flatten()),
            // The message was read before: this costs the file, not its chat.
            Err(Error::Flood { .. }) if current.is_some() => return Ok(Err(Fetch::Failed)),
            Err(e) if current.is_some() && super::refresh_passes(&e) => None,
            Err(e) => return Err(e),
            Ok(None) => None,
        };
        let download = match (found, current.take()) {
            (Some(Some(m)), _) => {
                let Some(media) = m.media else {
                    return Ok(Err(Fetch::Unavailable));
                };
                let Some((file_id, download)) = attachment(&media, limit) else {
                    return Ok(Err(Fetch::Unavailable));
                };
                // The download settings leave this file as it is.
                if excluded(policy, row, &media) {
                    return Ok(Err(Fetch::Unavailable));
                }
                // A database error leaves this file as it is, for the next run.
                let same = matches_current(db, row, message, file_id).await;
                if same.is_err() {
                    ta_say::say!(
                        Warn,
                        "telegram_backup",
                        "Media verification could not check a file: archive database operation failed"
                    );
                }
                if download.expected_bytes.is_some_and(|n| n > limit) || !same.unwrap_or(false) {
                    return Ok(Err(Fetch::Unavailable));
                }
                thumb = video_thumb(&row.kind, &media);
                download
            }
            // The first read found no message: nothing to verify against.
            (Some(None), None) => return Ok(Err(Fetch::Unavailable)),
            // The first read missed its deadline.
            (None, None) => continue,
            (_, Some(old)) => old,
        };
        let download = &*current.insert(download);
        let dir = tempfile::tempdir_in(&cfg.media_path)?;
        let path = dir.path().join("media");
        let options = DownloadOptions {
            parallel: parallel(policy),
            ..Default::default()
        };
        match waited(inside, "_fetch_media_bytes_bounded", || {
            timed(time, reader.save(download, &path, &options))
        })
        .await
        {
            Ok(Some(FileOutcome::Saved { .. })) => return Ok(Ok((dir, thumb))),
            Ok(Some(FileOutcome::Exists)) => return Ok(Err(Fetch::Failed)),
            Ok(None) | Err(Error::RefreshFile | Error::Size | Error::Short) => continue,
            // The next attempt reads the message again for a new location.
            // 9.x waits before it, never after the last attempt
            // (telegram_backup.py:5043-5065).
            Err(e) if e.is_media_location() => {
                if attempt + 1 < refresh.max_attempts {
                    tokio::time::sleep(refresh.location_wait(attempt)).await;
                }
            }
            // As in 9.x (telegram_backup.py:2878-2881), it costs this file.
            Err(Error::Flood { .. }) => return Ok(Err(Fetch::Failed)),
            Err(e) => return Err(e),
        }
    }
    Ok(Err(Fetch::Failed))
}

/// The staged download, and Telegram's own thumbnail of the attachment that
/// passed verification, for a video.
type Fetched = (TempDir, Option<Download>);

/// Telegram's thumbnail of a video, an animation or a round video.
fn video_thumb(kind: &str, media: &e::MessageMedia) -> Option<Download> {
    if !matches!(kind, "video" | "animation" | "video_note") {
        return None;
    }
    let e::MessageMedia::Document(m) = media else {
        return None;
    };
    let Some(e::Document::Document(d)) = &m.document else {
        return None;
    };
    Download::video_thumb(d)
}

#[async_trait::async_trait]
trait Fetcher: Send {
    async fn fetch(&mut self, row: &MediaRow, message: i64) -> Result<Fetched, Fetch>;
}

struct Telegram<'a> {
    db: &'a Database,
    cfg: &'a Config,
    reader: &'a Reader<'a>,
    refresh: &'a RefreshPolicy,
    /// Chats whose messages Telegram refused with a long FloodWait.
    flooded: Ids,
    failure: Option<Error>,
}

#[async_trait::async_trait]
impl Fetcher for Telegram<'_> {
    async fn fetch(&mut self, row: &MediaRow, message: i64) -> Result<Fetched, Fetch> {
        if self.failure.is_some() || self.flooded.contains(&row.chat_id) {
            return Err(Fetch::Unavailable);
        }
        match transfer(self.db, self.reader, self.cfg, self.refresh, row, message).await {
            Ok(result) => result,
            // 9.x reads the messages of a chat together, so its other files fail
            // too, and the next chat goes on (telegram_backup.py:2791-2797).
            Err(e @ Error::Flood { .. }) => {
                ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Cannot access chat for media verification: {}",
                    ta_capture::reason(&e)
                );
                self.flooded.insert(row.chat_id);
                Err(Fetch::Unavailable)
            }
            Err(e @ (Error::Stopped | Error::Unauthorized | Error::Store)) => {
                self.failure = Some(e);
                Err(Fetch::Unavailable)
            }
            Err(Error::Rpc { .. } | Error::Invalid(_)) => Err(Fetch::Unavailable),
            Err(_) => Err(Fetch::Failed),
        }
    }
}

/// The 320 px still of a file verification downloaded again, as 9.x saves
/// it through _process_media (telegram_backup.py:2844 and :5537-5549).
/// Telegram's own thumbnail of the verified attachment comes first for a
/// video. Best effort.
async fn still(reader: &Reader<'_>, cfg: &Config, row: &MediaRow, thumb: Option<Download>) {
    let Ok(root) = std::path::absolute(&cfg.media_path) else {
        return;
    };
    let Some(path) = row
        .file_path
        .as_deref()
        .and_then(|p| ta_media::layout::resolve_stored_media_path(&root, p))
    else {
        return;
    };
    let telegram = async { reader.source.read_small(thumb.as_ref()?).await };
    let cache = cfg.thumbnail_cache.as_deref();
    ta_thumbnails::still::pregenerate(&root, cache, &path, telegram).await;
}

// The scanner owns its blocking worker and staging file. Hand only the
// request to the async task so the borrowed account never outlives the sweep.
async fn scan(
    db: &Database,
    cfg: &Config,
    account: i32,
    skip: Ids,
    fetcher: &mut impl Fetcher,
) -> ta_media_db::Result<(VerifyReport, Vec<(MediaRow, Option<Download>)>)> {
    let (tx, mut rx) = mpsc::channel::<Request>(1);
    let worker = ta_media_db::verify_media(
        db,
        &cfg.media_path,
        account.into(),
        skip,
        move |row, message, file| {
            if !row.downloaded {
                return Fetch::Unavailable;
            }
            let (reply, result) = oneshot::channel();
            if tx
                .blocking_send(Request {
                    row: row.clone(),
                    message,
                    reply,
                })
                .is_err()
            {
                return Fetch::Unavailable;
            }
            match result.blocking_recv() {
                Ok(Ok(dir)) => match File::open(dir.path().join("media"))
                    .and_then(|mut src| io::copy(&mut src, file))
                {
                    Ok(_) => Fetch::Complete,
                    Err(_) => Fetch::Failed,
                },
                Ok(Err(state)) => state,
                Err(_) => Fetch::Unavailable,
            }
        },
    );
    // Each download's thumbnail waits here, in memory. Only a repair the
    // archive accepted, by digest or size, gets a still in the cache.
    let mut fetched = Vec::new();
    let requests = async {
        while let Some(request) = rx.recv().await {
            let reply = fetcher
                .fetch(&request.row, request.message)
                .await
                .map(|(dir, thumb)| {
                    fetched.push((request.row, thumb));
                    dir
                });
            let _ = request.reply.send(reply);
        }
    };
    let report = tokio::join!(worker, requests).0?;
    fetched.retain(|(row, _)| report.repaired.contains(&row.key));
    Ok((report, fetched))
}

pub(super) async fn run(
    db: &Database,
    reader: &Reader<'_>,
    cfg: &Config,
    account: i32,
    skip: Ids,
) -> Result<VerifyReport, ta_capture::CaptureError> {
    let mut fetcher = Telegram {
        db,
        cfg,
        reader,
        refresh: RefreshPolicy::from_env(),
        flooded: Ids::new(),
        failure: None,
    };
    let (report, repaired) = scan(db, cfg, account, skip, &mut fetcher)
        .await
        .map_err(|_| ta_backup::Error::Storage)?;
    if let Some(e) = fetcher.failure {
        return Err(e.into());
    }
    for (row, thumb) in repaired {
        // Best effort: without its shared copy the file is still complete.
        if cfg.deduplicate_media {
            let _ = ta_media_db::share_repaired(db, &cfg.media_path, &row).await;
        }
        still(reader, cfg, &row, thumb).await;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::super::{
        Replies, Source, t,
        tests::{document, youtube_page},
    };
    use super::*;
    use std::{
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use ta_media::MediaKey;
    struct Synthetic<'a> {
        db: &'a Database,
        calls: usize,
    }

    #[async_trait::async_trait]
    impl Fetcher for Synthetic<'_> {
        async fn fetch(&mut self, row: &MediaRow, message: i64) -> Result<Fetched, Fetch> {
            self.calls += 1;
            assert!(matches_current(self.db, row, message, 41).await.unwrap());
            assert!(!matches_current(self.db, row, message, 42).await.unwrap());
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("media"), b"abc").unwrap();
            Ok((dir, None))
        }
    }

    #[tokio::test]
    async fn verifies_only_same_attachment_and_uses_private_staging() {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(cfg.media_path.join("7")).unwrap();
        let path = cfg.media_path.join("7/video");
        std::fs::write(&path, b"x").unwrap();
        let mut fetcher = Synthetic { db: &db, calls: 0 };
        let (r, _) = scan(&db, &cfg, 1, [8].into(), &mut fetcher).await.unwrap();
        assert_eq!(r.redownloaded, 1);
        assert_eq!(std::fs::read(path).unwrap(), b"abc");
        let (r, _) = scan(&db, &cfg, 1, [8].into(), &mut fetcher).await.unwrap();
        assert_eq!(r.corrupted, 0);
        assert_eq!(fetcher.calls, 1);
    }

    // Each download carries the thumbnail of the attachment it fetched. Its
    // id says which download a still would come from.
    struct Swapped(Vec<&'static [u8]>);
    fn thumb(id: i64) -> Download {
        Download {
            location: ta_telegram::tl::types::InputDocumentFileLocation {
                id,
                access_hash: 0,
                file_reference: vec![],
                thumb_size: "m".into(),
            }
            .into(),
            dc: None,
            expected_bytes: None,
            max_bytes: 1024,
        }
    }
    fn thumb_id(download: &Download) -> i64 {
        match &download.location {
            e::InputFileLocation::InputDocumentFileLocation(l) => l.id,
            _ => unreachable!(),
        }
    }
    #[async_trait::async_trait]
    impl Fetcher for Swapped {
        async fn fetch(&mut self, _: &MediaRow, _: i64) -> Result<Fetched, Fetch> {
            let bytes = self.0.remove(0);
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("media"), bytes).unwrap();
            Ok((dir, Some(thumb(bytes.len() as i64))))
        }
    }

    // The still comes from the attachment whose bytes the archive accepted,
    // never from a download it rejected or a fresh lookup of the message.
    #[tokio::test]
    async fn only_an_accepted_repair_gets_a_still_from_its_verified_attachment() {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(cfg.media_path.join("7")).unwrap();
        let path = cfg.media_path.join("7/video");
        std::fs::write(&path, b"x").unwrap();
        let mut fetcher = Swapped(vec![b"swapped", b"abc"]);
        let (r, stills) = scan(&db, &cfg, 1, [8].into(), &mut fetcher).await.unwrap();
        assert_eq!(r.redownloaded, 0);
        assert!(stills.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
        let (r, stills) = scan(&db, &cfg, 1, [8].into(), &mut fetcher).await.unwrap();
        assert_eq!(r.redownloaded, 1);
        let ids: Vec<i64> = stills
            .iter()
            .map(|(_, t)| thumb_id(t.as_ref().unwrap()))
            .collect();
        assert_eq!(ids, [3]);
    }

    struct Reject(Fetch);
    #[async_trait::async_trait]
    impl Fetcher for Reject {
        async fn fetch(&mut self, _: &MediaRow, _: i64) -> Result<Fetched, Fetch> {
            Err(self.0)
        }
    }

    #[tokio::test]
    async fn unavailable_is_not_a_failed_transfer_and_corrupt_bytes_survive() {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        for chat in ["7", "8"] {
            std::fs::create_dir_all(cfg.media_path.join(chat)).unwrap();
        }
        let original = cfg.media_path.join("8/other");
        std::fs::write(&original, b"x").unwrap();
        let (result, _) = scan(&db, &cfg, 1, Ids::new(), &mut Reject(Fetch::Unavailable))
            .await
            .unwrap();
        assert_eq!((result.failed, result.refetch), (2, 0));
        let (result, _) = scan(&db, &cfg, 1, Ids::new(), &mut Reject(Fetch::Failed))
            .await
            .unwrap();
        assert_eq!((result.failed, result.refetch), (2, 1));
        assert_eq!(std::fs::read(original).unwrap(), b"x");
        let remaining: Vec<(i32, i64)> = rows!(
            &db,
            fetch_all,
            "SELECT account_id,chat_id FROM media WHERE downloaded=1 ORDER BY account_id"
        )
        .unwrap();
        assert_eq!(remaining, [(1, 8), (2, 7)]);
    }

    // Telegram keeps expiring the reference of the same file. `stall` makes
    // every fetch of the message after the first one hang.
    struct Expiring {
        saves: AtomicUsize,
        lookups: AtomicUsize,
        stall: bool,
    }
    impl Source for Expiring {
        async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            if self.lookups.fetch_add(1, Ordering::Relaxed) > 0 && self.stall {
                std::future::pending::<()>().await;
            }
            Ok([(1, Some(document(41, 3)))].into())
        }
    }
    impl Transfer for Expiring {
        async fn save(
            &self,
            _: &Download,
            _: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            self.saves.fetch_add(1, Ordering::Relaxed);
            Err(Error::RefreshFile)
        }
    }

    fn expiring(stall: bool) -> Expiring {
        Expiring {
            saves: AtomicUsize::new(0),
            lookups: AtomicUsize::new(0),
            stall,
        }
    }

    // The fixture's row in chat 7 of account 1.
    fn video() -> MediaRow {
        MediaRow {
            key: MediaKey {
                account_id: 1,
                id: "v".into(),
            },
            chat_id: 7,
            kind: "video".into(),
            file_name: Some("video".into()),
            file_path: Some("7/video".into()),
            file_size: Some(3),
            content_hash: None,
            downloaded: true,
            skip_reason: None,
            width: None,
            height: None,
        }
    }

    fn refresh_policy(key: &'static str, value: Option<&'static str>) -> RefreshPolicy {
        RefreshPolicy::from_lookup(|name| (name == key).then_some(value).flatten().map(Into::into))
    }

    // The first `failures` saves fail with a media location error.
    struct Located {
        name: &'static str,
        failures: usize,
        saves: AtomicUsize,
        lookups: AtomicUsize,
    }
    impl Source for Located {
        async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            Ok([(1, Some(document(41, 3)))].into())
        }
    }
    impl Transfer for Located {
        async fn save(
            &self,
            _: &Download,
            path: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            if self.saves.fetch_add(1, Ordering::Relaxed) < self.failures {
                return Err(Error::Rpc {
                    code: 400,
                    name: self.name.into(),
                    value: None,
                });
            }
            std::fs::write(path, b"abc")?;
            Ok(FileOutcome::Saved { bytes: 3 })
        }
    }

    // Verification re-downloads through 9.x's download loop
    // (telegram_backup.py:2844, :5039-5065): a media location error reads
    // the message again, waits and tries the file again. On every attempt
    // it ends as a failed repair, as an expired reference does.
    #[tokio::test]
    async fn a_media_location_error_in_verification_reads_the_message_again() {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        let refresh = refresh_policy("BACKOFF_MIN_SECONDS", Some("0"));
        for (name, failures, repaired, seen) in [
            ("LOCATION_NOT_AVAILABLE", 1, true, (2, 2)),
            ("LOCATION_INVALID", 1, true, (2, 2)),
            ("LOCATION_INVALID", usize::MAX, false, (3, 3)),
        ] {
            let source = Located {
                name,
                failures,
                saves: AtomicUsize::new(0),
                lookups: AtomicUsize::new(0),
            };
            let started = std::time::Instant::now();
            let result = transfer(&db, &source, &cfg, &refresh, &video(), 1)
                .await
                .unwrap();
            assert!(started.elapsed() >= Duration::from_millis(500), "{name}");
            assert_eq!(result.is_ok(), repaired, "{name} {failures}");
            if !repaired {
                assert!(matches!(result, Err(Fetch::Failed)), "{name}");
            }
            let counts = (
                source.saves.load(Ordering::Relaxed),
                source.lookups.load(Ordering::Relaxed),
            );
            assert_eq!(counts, seen, "{name} {failures}");
        }
    }

    // Verification tries a file MEDIA_REFRESH_MAX_ATTEMPTS times, as 9.x
    // does through `_process_media` (telegram_backup.py:2844, :4962-4964).
    #[tokio::test]
    async fn verification_tries_a_file_media_refresh_max_attempts_times() {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        for (value, tries) in [(None, 3), (Some("5"), 5), (Some("1"), 1), (Some("0"), 0)] {
            let refresh = refresh_policy("MEDIA_REFRESH_MAX_ATTEMPTS", value);
            let source = expiring(false);
            let result = transfer(&db, &source, &cfg, &refresh, &video(), 1)
                .await
                .unwrap();
            assert!(matches!(result, Err(Fetch::Failed)), "{value:?}");
            let seen = (
                source.saves.load(Ordering::Relaxed),
                source.lookups.load(Ordering::Relaxed),
            );
            assert_eq!(seen, (tries, tries), "MEDIA_REFRESH_MAX_ATTEMPTS={value:?}");
        }
    }

    // A fetch of the message stops at MEDIA_REFRESH_TIMEOUT_SECONDS, as 9.x's
    // `_refresh_message_for_media` does (telegram_backup.py:4898-4902).
    #[tokio::test]
    async fn a_stalled_refresh_in_verification_stops_at_media_refresh_timeout_seconds() {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        let refresh = refresh_policy("MEDIA_REFRESH_TIMEOUT_SECONDS", Some("1"));
        let source = expiring(true);
        let start = std::time::Instant::now();
        // The first attempt reads the message and fails. The 2 refreshes after
        // it hang, and each stops at 1 second. With 120 seconds, the bound fails.
        // Each stopped refresh keeps the old reference, so every attempt saves.
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            transfer(&db, &source, &cfg, &refresh, &video(), 1),
        )
        .await
        .expect("each refresh stops at MEDIA_REFRESH_TIMEOUT_SECONDS")
        .unwrap();
        assert!(matches!(result, Err(Fetch::Failed)));
        assert!(start.elapsed() >= Duration::from_secs(2));
        let seen = (
            source.saves.load(Ordering::Relaxed),
            source.lookups.load(Ordering::Relaxed),
        );
        assert_eq!(seen, (3, 3));
    }

    // What every lookup after the first one returns.
    enum Refresh {
        Deleted,
        Fails(fn() -> Error),
    }
    struct Unrefreshed {
        refresh: Refresh,
        saves: AtomicUsize,
        lookups: AtomicUsize,
    }
    impl Source for Unrefreshed {
        async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            if self.lookups.fetch_add(1, Ordering::Relaxed) == 0 {
                return Ok([(1, Some(document(41, 3)))].into());
            }
            match &self.refresh {
                Refresh::Deleted => Ok([(1, None)].into()),
                Refresh::Fails(error) => Err(error()),
            }
        }
    }
    impl Transfer for Unrefreshed {
        async fn save(
            &self,
            _: &Download,
            _: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            self.saves.fetch_add(1, Ordering::Relaxed);
            Err(Error::RefreshFile)
        }
    }

    async fn verify_with(refresh: Refresh) -> (ta_telegram::Result<Fetch>, usize, usize) {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        let policy = refresh_policy("MEDIA_REFRESH_MAX_ATTEMPTS", None);
        let source = Unrefreshed {
            refresh,
            saves: AtomicUsize::new(0),
            lookups: AtomicUsize::new(0),
        };
        let result = transfer(&db, &source, &cfg, &policy, &video(), 1)
            .await
            .map(|r| r.map(|_| Fetch::Complete).unwrap_or_else(|state| state));
        let seen = (
            source.saves.load(Ordering::Relaxed),
            source.lookups.load(Ordering::Relaxed),
        );
        (result, seen.0, seen.1)
    }

    // Says which transfer the settings asked for.
    struct Asked(t::Message, std::sync::Mutex<Vec<Option<usize>>>);
    impl Source for Asked {
        async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            Ok([(1, Some(self.0.clone()))].into())
        }
    }
    impl Transfer for Asked {
        async fn save(
            &self,
            _: &Download,
            path: &Path,
            options: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            let requests = options.parallel.map(|p| p.requests);
            self.1.lock().unwrap().push(requests);
            std::fs::write(path, b"abc").unwrap();
            Ok(FileOutcome::Saved { bytes: 3 })
        }
    }

    // VERIFY_MEDIA fetches through 9.16.0's `_process_media`, which reads these
    // settings (telegram_backup.py:5396, :5410, :5618).
    #[tokio::test]
    async fn verification_follows_the_download_settings() {
        let (dir, db) = super::super::tests::fixture().await;
        let refresh = refresh_policy("MEDIA_REFRESH_MAX_ATTEMPTS", None);
        for (key, value, kind, asked) in [
            ("DOWNLOAD_MEDIA_TYPES", "photo", "video", None),
            ("DOWNLOAD_MEDIA_TYPES", "video", "video", Some(None)),
            (
                "DOWNLOAD_DOCUMENT_MIME_TYPES",
                "application/pdf",
                "document",
                None,
            ),
            (
                "DOWNLOAD_DOCUMENT_MIME_TYPES",
                "text/plain",
                "document",
                Some(None),
            ),
            ("PARALLEL_DOWNLOAD_ENABLED", "true", "video", Some(Some(4))),
            ("DOWNLOAD_YOUTUBE_VIDEOS", "false", "video", None),
            ("DOWNLOAD_YOUTUBE_VIDEOS", "true", "video", Some(None)),
        ] {
            let root = dir.path().to_str().unwrap();
            let vars = [
                ("BACKUP_PATH", root),
                ("PARALLEL_DOWNLOAD_CONNECTIONS", "4"),
                (key, value),
            ];
            let cfg = Config::from_map(vars).unwrap();
            std::fs::create_dir_all(&cfg.media_path).unwrap();
            let message = match key {
                "DOWNLOAD_YOUTUBE_VIDEOS" => youtube_page(41, 3),
                _ => document(41, 3),
            };
            let source = Asked(message, Default::default());
            let row = MediaRow {
                kind: kind.into(),
                ..video()
            };
            let result = transfer(&db, &source, &cfg, &refresh, &row, 1)
                .await
                .unwrap();
            assert_eq!(result.is_ok(), asked.is_some(), "{key}={value}");
            if let Err(state) = result {
                assert_eq!(state, Fetch::Unavailable, "{key}={value}");
            }
            let seen = source.1.into_inner().unwrap();
            assert_eq!(seen, asked.into_iter().collect::<Vec<_>>(), "{key}={value}");
        }
    }

    // 9.x's refresh returns None when it finds no message (telegram_backup.py:
    // 4916-4918), and the file is tried again with the old reference until
    // MEDIA_REFRESH_MAX_ATTEMPTS runs out (:5004-5019).
    #[tokio::test]
    async fn a_refresh_without_a_message_keeps_the_reference_in_verification() {
        let (result, saves, lookups) = verify_with(Refresh::Deleted).await;
        assert!(matches!(result, Ok(Fetch::Failed)), "{result:?}");
        assert_eq!((saves, lookups), (3, 3));
    }

    // A refresh that Telegram fails also returns None in 9.x
    // (telegram_backup.py:4913-4915). A protocol failure is not in that list
    // and still stops the transfer.
    #[tokio::test]
    async fn a_refresh_that_telegram_fails_keeps_the_reference_in_verification() {
        for (name, error) in [
            (
                "rpc",
                (|| Error::Rpc {
                    code: 400,
                    name: "MSG_ID_INVALID".into(),
                    value: None,
                }) as fn() -> Error,
            ),
            ("disconnected", || Error::Disconnected),
        ] {
            let (result, saves, lookups) = verify_with(Refresh::Fails(error)).await;
            assert!(matches!(result, Ok(Fetch::Failed)), "{name}: {result:?}");
            assert_eq!((saves, lookups), (3, 3), "{name}");
        }
        let (result, saves, _) = verify_with(Refresh::Fails(|| Error::Invalid("protocol"))).await;
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
        assert_eq!(saves, 1);
    }

    // A refresh that meets a long FloodWait does not try the old reference
    // again. It costs the file, never the run.
    #[tokio::test]
    async fn a_flood_during_a_refresh_costs_the_file() {
        let flood = || Error::Flood {
            seconds: 4000,
            premium: false,
        };
        let (result, saves, lookups) = verify_with(Refresh::Fails(flood)).await;
        assert!(matches!(result, Ok(Fetch::Failed)), "{result:?}");
        assert_eq!((saves, lookups), (1, 2));
    }

    /// Serves the 3 bytes of the video, or the 2 bytes of the cover photo.
    struct Covered;
    impl Source for Covered {
        async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            Ok([(1, Some(super::super::tests::covered(41, 90)))].into())
        }
    }
    impl Transfer for Covered {
        async fn save(
            &self,
            file: &Download,
            path: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            let bytes = &b"abc"[..file.expected_bytes.unwrap() as usize];
            std::fs::write(path, bytes)?;
            Ok(FileOutcome::Saved {
                bytes: bytes.len() as u64,
            })
        }
    }

    // A 9.x archive holds the video of such a preview under the photo's id.
    // Verification fetches the same file again.
    #[tokio::test]
    async fn verification_of_a_preview_with_a_cover_photo_fetches_the_video() {
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        let refresh = refresh_policy("MEDIA_REFRESH_MAX_ATTEMPTS", None);
        let mut row = video();
        row.kind = "webpage".into();
        let (staged, _) = transfer(&db, &Covered, &cfg, &refresh, &row, 1)
            .await
            .unwrap()
            .unwrap_or_else(|_| panic!("no file"));
        assert_eq!(std::fs::read(staged.path().join("media")).unwrap(), b"abc");
    }

    // As in the retry pass: the wait is outside the limits and costs nothing.
    #[tokio::test]
    async fn a_long_wait_in_verification_costs_no_attempt_and_sends_nothing() {
        use super::super::tests::{Scripted, strict, wait, wired};
        use ta_telegram::mock::Mock;
        let (dir, db) = super::super::tests::fixture().await;
        let mut cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        cfg.media.download_timeout_seconds = 30;
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        let refresh = strict("1");
        let ask = async |source: &Scripted| {
            let mock = Mock::new(|request: &[u8]| source.answer(request));
            let reader = wired(mock.backup(), &cfg);
            transfer(&db, &reader, &cfg, &refresh, &video(), 1).await
        };
        // Both limits are 30 seconds. A download waits 50 seconds inside its
        // own limit, as in 9.x.
        for (seconds, steps) in [
            (50, ["lookup", "lookup", "save"]),
            (61, ["lookup", "lookup", "save"]),
            (3600, ["lookup", "lookup", "save"]),
            (61, ["lookup", "save", "save"]),
            (3600, ["lookup", "save", "save"]),
        ] {
            let flooded = usize::from(steps[1] == "save");
            let steps = steps.into_iter().enumerate();
            let source =
                Scripted::new(steps.map(|(i, s)| (s, wait(seconds).filter(|_| i == flooded))));
            let done = ask(&source).await;
            let waits = source.done();
            assert!(matches!(done, Ok(Ok(_))), "{seconds}");
            assert!(waits.len() == 1 && waits[0] >= seconds.into(), "{waits:?}");
        }
        let source = Scripted::new((0..6).map(|_| ("lookup", wait(5))));
        let done = ask(&source).await;
        assert_eq!(source.done().len(), 5);
        assert!(matches!(done, Err(Error::Flood { .. })));
        let source = Scripted::new([("lookup", wait(3601))]);
        let done = ask(&source).await;
        assert!(source.done().is_empty());
        assert!(matches!(done, Err(Error::Flood { seconds: 3601, .. })));
        let source = Scripted::new([("lookup", None), ("save", wait(3601))]);
        let done = ask(&source).await;
        assert!(source.done().is_empty());
        assert!(matches!(done, Ok(Err(Fetch::Failed))));
    }

    // Two files of chat 7 and one of chat 8 are missing. As in 9.x
    // (telegram_backup.py:2791-2797), a chat whose messages can not be read
    // fails with one request, and its rows stay as they are.
    #[tokio::test]
    async fn a_long_wait_costs_verification_one_chat_or_one_file() {
        use super::super::tests::{chunk, found, sql, wired};
        use ta_telegram::mock::Mock;
        let other = || {
            let mut m = document(41, 3);
            m.peer_id = ta_telegram::PeerId::user(8).unwrap().into();
            Ok(found(m))
        };
        let flood = || Err((420, "FLOOD_WAIT_4000".to_owned()));
        let refused = || Err((401, "SESSION_REVOKED".to_owned()));
        let file = || Ok(chunk(b"abc".to_vec()));
        let cases = [
            (vec![flood(), other(), file()], Some((1, 2, 0))),
            // The first file of chat 7 fails and waits for the retry pass.
            (
                vec![
                    Ok(found(document(41, 3))),
                    flood(),
                    flood(),
                    other(),
                    file(),
                ],
                Some((1, 2, 1)),
            ),
            (vec![refused()], None),
        ];
        for (replies, expected) in cases {
            let (dir, db) = super::super::tests::fixture().await;
            sql(
                &db,
                "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                   VALUES (1,7,2,CURRENT_TIMESTAMP,0,0);
                 INSERT INTO media(account_id,chat_id,message_id,id,type,file_name,file_path,
                   file_size,downloaded,telegram_file_id)
                   VALUES (1,7,2,'v2','video','second','7/second',3,1,'41');",
            )
            .await;
            let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
            for chat in ["7", "8"] {
                std::fs::create_dir_all(cfg.media_path.join(chat)).unwrap();
            }
            let left = std::sync::Mutex::new(std::collections::VecDeque::from(replies));
            let mock = Mock::new(|_: &[u8]| left.lock().unwrap().pop_front().unwrap());
            let r = run(&db, &wired(mock.backup(), &cfg), &cfg, 1, Ids::new()).await;
            assert!(left.lock().unwrap().is_empty(), "{expected:?}");
            let counts = r.ok().map(|r| (r.redownloaded, r.failed, r.refetch));
            assert_eq!(counts, expected);
        }
    }

    #[tokio::test]
    async fn a_short_file_in_verification_is_tried_again() {
        use super::super::tests::{Scripted, strict};
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        for (last, whole) in [(None, true), (Some(Error::Short), false)] {
            let source = Scripted::new([
                ("lookup", None),
                ("save", Some(Error::Short)),
                ("lookup", None),
                ("save", last),
            ]);
            let done = transfer(&db, &source, &cfg, &strict("2"), &video(), 1)
                .await
                .unwrap();
            source.done();
            assert_eq!(done.is_ok(), whole);
            assert!(whole || matches!(done, Err(Fetch::Failed)));
        }
    }

    // One failed read of the archive must not look like a broken session,
    // which ends the run.
    #[tokio::test]
    async fn a_database_error_in_verification_costs_one_file() {
        use super::super::tests::{Scripted, sql, strict};
        let (dir, db) = super::super::tests::fixture().await;
        let cfg = Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
        std::fs::create_dir_all(&cfg.media_path).unwrap();
        sql(&db, "ALTER TABLE media RENAME TO held").await;
        let source = Scripted::new([("lookup", None)]);
        let done = transfer(&db, &source, &cfg, &strict("3"), &video(), 1).await;
        source.done();
        assert!(matches!(done, Ok(Err(Fetch::Unavailable))));
        sql(&db, "ALTER TABLE held RENAME TO media").await;
        let source = Scripted::new([("lookup", None), ("save", None)]);
        let done = transfer(&db, &source, &cfg, &strict("3"), &video(), 1).await;
        assert!(matches!(done, Ok(Ok(_))));
        // A session store that is really broken still ends it.
        let source = Scripted::new([("lookup", Some(Error::Store))]);
        let done = transfer(&db, &source, &cfg, &strict("3"), &video(), 1).await;
        assert!(matches!(done, Err(Error::Store)));
    }
}
