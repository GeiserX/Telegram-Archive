// SPDX-License-Identifier: GPL-3.0-or-later
use super::super::{
    Replies,
    tests::{
        Scripted, archive, chunk, document, fixture, found, message, sql, strict, wait, wired,
        youtube_page,
    },
};
use super::*;
#[path = "killed.rs"]
mod killed;
#[cfg(unix)]
#[path = "refused.rs"]
mod refused;
use std::sync::atomic::{AtomicUsize, Ordering};
use ta_telegram::{mock::Mock, tl::Deserializable};

fn config(dir: &tempfile::TempDir) -> Config {
    Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap()
}

fn pass<'a>(db: &'a Database, cfg: &'a Config) -> Pass<'a> {
    static DEFAULT: std::sync::OnceLock<RefreshPolicy> = std::sync::OnceLock::new();
    refreshing(
        db,
        cfg,
        DEFAULT.get_or_init(|| RefreshPolicy::from_lookup(|_| None)),
    )
}

fn refreshing<'a>(db: &'a Database, cfg: &'a Config, refresh: &'a RefreshPolicy) -> Pass<'a> {
    Pass {
        db,
        account: 1,
        cfg,
        skip: &cfg.accounts[0].filters.skip_media_chat_ids,
        refresh,
    }
}

// 9.x adapter.py _document_mime_condition: a row its SQL keeps is never
// marked filtered, even where the exact predicate would decline it.
#[test]
fn document_filter_marks_only_what_the_9x_sql_declines() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("DOWNLOAD_DOCUMENT_MIME_TYPES", "application/pdf"),
    ])
    .unwrap();
    for (mime, name, declined) in [
        // Kept by the SQL, declined by the predicate.
        (None, Some(".pdf"), false),
        (Some("application/pdfx; a=b"), None, false),
        // Kept by both.
        (None, None, false),
        (None, Some("REPORT.PDF"), false),
        (Some("Application/PDF ; charset=utf-8"), None, false),
        (Some("text/plain"), Some("notes.pdf"), false),
        // Declined by both.
        (Some("text/plain"), None, true),
        (Some("text/plain"), Some("x.txt"), true),
        (None, Some("pdf"), true),
    ] {
        assert_eq!(
            filtered(&cfg.media, "document", mime, name),
            declined,
            "{mime:?} {name:?}"
        );
    }
    assert!(!filtered(&cfg.media, "photo", Some("text/plain"), None));
}

// 9.x runs that check in SQLite, whose LOWER and LIKE fold ASCII only. A
// KELVIN SIGN (U+212A) lowercases to `k` in Unicode but not there.
#[test]
fn document_filter_folds_case_like_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("DOWNLOAD_DOCUMENT_MIME_TYPES", "video/x-matroska"),
    ])
    .unwrap();
    assert!(cfg.media.download_document_mime_extensions.contains(".mkv"));
    for (mime, name, declined) in [
        (None, Some("FILM.MKV"), false),
        (None, Some("FILM.M\u{212A}V"), true),
        (Some("VIDEO/X-MATROSKA"), None, false),
        (Some("VIDEO/X-MATROS\u{212A}A"), None, true),
        (Some("VIDEO/X-MATROS\u{212A}A; codecs=x"), None, true),
    ] {
        assert_eq!(
            filtered(&cfg.media, "document", mime, name),
            declined,
            "{mime:?} {name:?}"
        );
    }
}

#[tokio::test]
async fn filters_precede_limit_and_reclassify_even_capped_and_downloaded_rows() {
    let (dir, db) = fixture().await;
    sql(&db, "UPDATE media SET skip_reason='oversize';
        UPDATE media SET downloaded=0 WHERE account_id=1 AND chat_id=8;
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1002)
        INSERT INTO media(chat_id,message_id,id,type,file_size,downloaded)
        SELECT 7,1,'a'||i,'photo',1,0 FROM n;
        INSERT INTO media(chat_id,message_id,id,type,mime_type,file_name,file_size,downloaded,download_attempts,skip_reason)
        VALUES (7,1,'map','geo',NULL,NULL,0,0,6,'map_not_served'),
               (7,1,'b','document',NULL,NULL,NULL,0,1,'filtered'),
               (7,1,'c','document',NULL,'REPORT.PDF',1048576,0,0,NULL),
               (7,1,'d','document','Application/PDF ; charset=utf-8',NULL,9,0,0,NULL),
               (7,1,'e','document',NULL,'x.txt',9,0,5,NULL),
               (7,1,'f','document','text/plain',NULL,1048577,0,5,'filtered'),
               (7,1,'g','document','application/pdf',NULL,1048577,0,5,'filtered'),
               (7,1,'h','document','application/pdf',NULL,9,0,5,'oversize');").await;
    let mut cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("MAX_MEDIA_SIZE_MB", "1"),
        ("DOWNLOAD_MEDIA_TYPES", "document,video"),
        ("DOWNLOAD_DOCUMENT_MIME_TYPES", "application/pdf"),
        ("SKIP_MEDIA_CHAT_IDS", "8"),
    ])
    .unwrap();
    let mut r = Report::default();
    let work = pass(&db, &cfg).queue(&mut r).await.unwrap();
    assert_eq!(
        work.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(),
        ["c", "d", "b"]
    );
    assert_eq!((r.oversize, r.filtered, r.capped), (1, 1004, 1));
    let mut next = Report::default();
    pass(&db, &cfg).queue(&mut next).await.unwrap();
    assert_eq!((next.oversize, next.filtered, next.cleared), (0, 0, 0));
    cfg.media.download_media_types.clear();
    cfg.media.download_document_mime_types.clear();
    cfg.media.max_media_size_mb = 0;
    cfg.accounts[0].filters.skip_media_chat_ids.clear();
    let mut r = Report::default();
    let work = pass(&db, &cfg).queue(&mut r).await.unwrap();
    assert_eq!((work.len(), r.capped), (1000, 4));
    assert!(work.iter().all(|v| v.attempts == 0));
    let reasons: Vec<(i32,String,String)> = rows!(&db, fetch_all,
        "SELECT account_id,id,skip_reason FROM media WHERE skip_reason IS NOT NULL ORDER BY account_id").unwrap();
    assert_eq!(
        reasons,
        [
            (1, "map".into(), "map_not_served".into()),
            (2, "v".into(), "oversize".into())
        ]
    );
}

struct Missing(AtomicUsize);
impl Source for Missing {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        assert_eq!(chat, 7);
        assert!(!ids.is_empty() && ids.len() <= 100);
        self.0.fetch_add(1, Ordering::Relaxed);
        if ids.contains(&101) {
            return Err(Error::Disconnected);
        }
        Ok(ids
            .iter()
            .filter(|&&id| id != 2)
            .map(|&id| (id, (id == 3).then(|| message(id))))
            .collect())
    }
}
impl Transfer for Missing {
    async fn save(
        &self,
        _: &Download,
        _: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        panic!("no transferable attachment")
    }
}

/// Rows of a topic SKIP_TOPIC_IDS skips, known from the stored message, do
/// not take the queue's 1,000 places, so an eligible row still gets one.
#[tokio::test]
async fn skipped_topic_rows_leave_room_for_eligible_ones() {
    let (dir, db) = fixture().await;
    sql(
        &db,
        "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned,reply_to_top_id)
          VALUES (1,7,2,CURRENT_TIMESTAMP,0,0,5);
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1001)
        INSERT INTO media(chat_id,message_id,id,type,file_size,downloaded)
        SELECT 7,2,'a'||i,'photo',1,0 FROM n;
        INSERT INTO media(chat_id,message_id,id,type,file_size,downloaded)
        VALUES (7,1,'z','photo',1,0);",
    )
    .await;
    let cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("SKIP_TOPIC_IDS", "7:5"),
    ])
    .unwrap();
    let mut r = Report::default();
    let work = pass(&db, &cfg).queue(&mut r).await.unwrap();
    assert!(work.iter().any(|v| v.id == "z"), "{}", work.len());
    assert!(work.iter().all(|v| !v.id.starts_with('a')));
    let (attempts,): (i64,) = rows!(
        &db,
        fetch_one,
        "SELECT sum(download_attempts) FROM media WHERE id LIKE 'a%'"
    )
    .unwrap();
    assert_eq!(attempts, 0);
}

#[tokio::test]
async fn a_missing_message_or_attachment_costs_one_attempt_and_a_failed_batch_none() {
    let (dir, db) = fixture().await;
    sql(
        &db,
        "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<101)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        SELECT 1,7,i,CURRENT_TIMESTAMP,0,0 FROM n;
        UPDATE media SET downloaded=0 WHERE chat_id=7;
        INSERT INTO media(chat_id,message_id,id,type,downloaded)
        SELECT 7,id,'v'||id,'video',0 FROM messages WHERE chat_id=7 AND account_id=1 AND id>1;
        INSERT INTO media(chat_id,message_id,id,type,downloaded) VALUES (7,1,'twin','video',0);",
    )
    .await;
    let mut cfg = config(&dir);
    cfg.media.max_media_download_attempts = 1;
    let source = Missing(AtomicUsize::new(0));
    let log = ta_say::capture();
    let r = pass(&db, &cfg).drain(&source, 1).await.unwrap();
    let line = format!(
        "WARNING - telegram_archive.telegram_backup - Cannot access chat for pending media retry: {}",
        ta_capture::reason(&Error::Disconnected)
    );
    assert_eq!(log.take(), [retrying(102), line]);
    assert_eq!(
        (source.0.load(Ordering::Relaxed), r.skipped, r.failed),
        (2, 101, 1)
    );
    let mut r = Report::default();
    let pending = pass(&db, &cfg).queue(&mut r).await.unwrap();
    assert_eq!((r.capped, pending.len()), (101, 1));
    let untouched: Vec<(i32,i64)> = rows!(&db,fetch_all,
       "SELECT account_id,message_id FROM media WHERE downloaded=0 AND download_attempts=0 ORDER BY account_id,message_id").unwrap();
    assert_eq!(untouched, [(1, 101), (2, 1)]);
}

fn failed(cause: &str) -> String {
    format!("ERROR - telegram_archive.telegram_backup - Error downloading media: {cause}")
}

fn retrying(rows: usize) -> String {
    format!("INFO - telegram_archive.telegram_backup - Retrying {rows} pending media downloads...")
}

/// Every lookup fails.
struct Closed(AtomicUsize);
impl Source for Closed {
    async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(Error::Disconnected)
    }
}
impl Transfer for Closed {
    async fn save(
        &self,
        _: &Download,
        _: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        panic!("unexpected transfer")
    }
}

/// 250 messages of one chat are three lookups. The first one that fails ends
/// the chat with one warning. The other chat has its own, and every row counts
/// as failed.
#[tokio::test]
async fn a_chat_that_cannot_be_looked_up_is_one_warning_in_a_pass() {
    let (dir, db) = fixture().await;
    let cfg = config(&dir);
    let source = Closed(AtomicUsize::new(0));
    let log = ta_say::capture();
    pass(&db, &cfg).drain(&source, 1).await.unwrap();
    assert_eq!(log.take(), Vec::<String>::new(), "nothing is pending");
    sql(
        &db,
        "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<250)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        SELECT 1,7,i,CURRENT_TIMESTAMP,0,0 FROM n;
        UPDATE media SET downloaded=0 WHERE account_id=1;
        INSERT INTO media(chat_id,message_id,id,type,downloaded)
        SELECT 7,id,'v'||id,'video',0 FROM messages WHERE chat_id=7 AND account_id=1 AND id>1;",
    )
    .await;
    let r = pass(&db, &cfg).drain(&source, 1).await.unwrap();
    assert_eq!((source.0.load(Ordering::Relaxed), r.failed), (2, 251));
    let line = format!(
        "WARNING - telegram_archive.telegram_backup - Cannot access chat for pending media retry: {}",
        ta_capture::reason(&Error::Disconnected)
    );
    assert_eq!(log.take(), [retrying(251), line.clone(), line]);
}

enum Action<'a> {
    Save,
    /// This many first saves stop early.
    Short(AtomicUsize),
    TooBig,
    Stop,
    Full,
    Edit(&'a Database),
    Unexpected,
}
struct Fake<'a>(t::Message, Action<'a>);
impl Source for Fake<'_> {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        assert_eq!((chat, ids), (7, &[1][..]));
        Ok([(1, Some(self.0.clone()))].into())
    }
}
impl Transfer for Fake<'_> {
    async fn save(
        &self,
        file: &Download,
        path: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        assert_eq!(file.expected_bytes, Some(3));
        match &self.1 {
            Action::Stop => return Err(Error::Cancelled),
            Action::Full => return Err(Error::File(io::ErrorKind::StorageFull.into())),
            Action::Short(left) if left.load(Ordering::Relaxed) > 0 => {
                left.fetch_sub(1, Ordering::Relaxed);
                return Err(Error::Short);
            }
            Action::TooBig => return Err(Error::Size),
            Action::Unexpected => panic!("unexpected transfer"),
            Action::Edit(db) => {
                sql(db,"INSERT INTO media_versions(account_id,chat_id,message_id,media_id,telegram_file_id,
                    type,downloaded,date,captured_at) VALUES(1,7,1,'v','41','document',0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
                    UPDATE media SET id='new',telegram_file_id='42',file_path=NULL,file_name=NULL
                    WHERE account_id=1 AND id='v';").await;
            }
            Action::Save | Action::Short(_) => {}
        }
        std::fs::write(path, b"abc").unwrap();
        Ok(FileOutcome::Saved { bytes: 3 })
    }
}

async fn pending(db: &Database) {
    sql(
        db,
        "UPDATE media SET downloaded=0,file_path=NULL,file_name=NULL,type='document',file_size=NULL
        WHERE account_id=1 AND id='v';",
    )
    .await;
}

#[tokio::test]
async fn live_mime_and_size_are_saved_without_spending_attempts_and_relaxation_resumes() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let mut cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("DOWNLOAD_MEDIA", "false"),
        ("DOWNLOAD_DOCUMENT_MIME_TYPES", "application/pdf"),
        ("MAX_MEDIA_SIZE_MB", "1"),
    ])
    .unwrap();
    let src = Fake(document(41, 1048577), Action::Unexpected);
    pass(&db, &cfg).drain(&src, 1).await.unwrap();
    let state: (String,String,i64,i32) = rows!(&db,fetch_one,
        "SELECT skip_reason,mime_type,file_size,download_attempts FROM media WHERE account_id=1 AND id='v'").unwrap();
    assert_eq!(state, ("filtered".into(), "text/plain".into(), 1048577, 0));
    cfg.media.download_document_mime_types.clear();
    let r = pass(&db, &cfg).drain(&src, 1).await.unwrap();
    assert_eq!(r.oversize, 1);
    cfg.media.max_media_size_mb = 0;
    let r = pass(&db, &cfg)
        .drain(&Fake(document(41, 3), Action::Save), 1)
        .await
        .unwrap();
    assert_eq!((r.cleared, r.downloaded), (1, 1));
}

fn rich(text: &str, part: bool) -> e::RichMessage {
    t::RichMessage {
        rtl: false,
        part,
        photos: vec![],
        documents: vec![],
        blocks: vec![
            t::PageBlockParagraph {
                text: t::TextPlain { text: text.into() }.into(),
            }
            .into(),
        ],
    }
    .into()
}

/// As 9.14.2's _apply_edit: a replacement whose rich caption is complete
/// takes that caption, even with empty wire text. A partial tree still keeps
/// the archived caption.
#[tokio::test]
async fn a_replacement_with_a_complete_rich_caption_takes_it() {
    for (part, caption) in [(false, "next caption"), (true, "prior")] {
        let (dir, db) = fixture().await;
        pending(&db).await;
        sql(
            &db,
            "UPDATE messages SET text='prior',raw_data='{}' WHERE account_id=1 AND chat_id=7;",
        )
        .await;
        let cfg = config(&dir);
        let mut m = document(42, 3);
        m.edit_date = Some(120);
        m.message = String::new();
        m.rich_message = Some(rich("next caption", part));
        let p = pass(&db, &cfg);
        let _ = p.drain(&Fake(m, Action::Stop), 1).await;
        let (text, raw): (String, String) = rows!(
            &db,
            fetch_one,
            "SELECT text,raw_data FROM messages WHERE account_id=1 AND chat_id=7 AND id=1"
        )
        .unwrap();
        assert_eq!(text, caption, "part={part}");
        assert_eq!(raw.contains("rich_message"), !part, "part={part}: {raw}");
    }
}

#[tokio::test]
async fn cancelled_replacement_is_durable_and_restart_does_not_version_twice() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    sql(
        &db,
        "UPDATE messages SET text='prior',raw_data='{}' WHERE account_id=1 AND chat_id=7;
        UPDATE media SET download_attempts=3 WHERE account_id=1 AND id='v';",
    )
    .await;
    let cfg = config(&dir);
    let mut m = document(42, 3);
    m.edit_date = Some(120);
    m.message = "next".into();
    let p = pass(&db, &cfg);
    assert!(matches!(
        p.drain(&Fake(m.clone(), Action::Stop), 1).await,
        Err(CaptureError::Telegram(_))
    ));
    let state: (String,String,i32,i32,String,String) = rows!(&db,fetch_one,
        "SELECT a.id,a.telegram_file_id,a.downloaded,a.download_attempts,m.text,v.text
         FROM media a JOIN messages m ON a.account_id=m.account_id AND a.chat_id=m.chat_id AND a.message_id=m.id
         JOIN message_versions v ON v.account_id=m.account_id AND v.chat_id=m.chat_id AND v.message_id=m.id
         WHERE a.account_id=1 AND a.chat_id=7").unwrap();
    assert_eq!(
        state,
        (
            "7_1_document_v1".into(),
            "42".into(),
            0,
            0,
            "next".into(),
            "prior".into()
        )
    );
    let r = p.drain(&Fake(m, Action::Save), 1).await.unwrap();
    assert_eq!((r.downloaded, r.twins), (1, 0));
    let (old,): (String,) = rows!(
        &db,
        fetch_one,
        "SELECT telegram_file_id FROM media_versions WHERE media_id='v'"
    )
    .unwrap();
    assert_eq!(old, "41");
    let (path,): (String,) = rows!(
        &db,
        fetch_one,
        "SELECT file_path FROM media WHERE id='7_1_document_v1'"
    )
    .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"abc");
    assert!(p.queue(&mut Report::default()).await.unwrap().is_empty());
}

#[tokio::test]
async fn stale_read_cannot_replace_and_late_completion_only_fills_its_own_version() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    p.drain(&Fake(document(42, 3), Action::Unexpected), 1)
        .await
        .unwrap();
    let r = p
        .drain(&Fake(document(41, 3), Action::Edit(&db)), 1)
        .await
        .unwrap();
    assert_eq!(r.downloaded, 1);
    let current: (String, i32, Option<String>) = rows!(
        &db,
        fetch_one,
        "SELECT telegram_file_id,downloaded,file_path FROM media WHERE id='new'"
    )
    .unwrap();
    assert_eq!(current, ("42".into(), 0, None));
    let (path,): (String,) = rows!(
        &db,
        fetch_one,
        "SELECT file_path FROM media_versions WHERE account_id=1 AND media_id='v' AND downloaded=1"
    )
    .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"abc");
}

#[tokio::test]
async fn repeated_short_transfer_costs_one_attempt_and_success_retires_only_the_pending_twin() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let log = ta_say::capture();
    let r = p
        .drain(&Fake(document(41, 3), Action::Short(3.into())), 1)
        .await
        .unwrap();
    assert_eq!(r.failed, 1);
    let early = "WARNING - telegram_archive.telegram_backup - Media download stopped early";
    assert_eq!(
        log.take(),
        [
            retrying(1),
            format!("{early} (attempt 1/3); retrying"),
            format!("{early} (attempt 2/3); retrying"),
            format!("{early} on all 3 attempt(s); leaving it for a future backup run"),
            failed(&ta_capture::reason(&Error::Short)),
        ]
    );
    let work = p.queue(&mut Report::default()).await.unwrap();
    assert_eq!(work[0].attempts, 1);
    sql(
        &db,
        "INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,telegram_file_id)
             VALUES(1,7,1,'z','document',0,'41')",
    )
    .await;
    let r = p
        .drain(&Fake(document(41, 3), Action::Save), 1)
        .await
        .unwrap();
    assert_eq!(r.downloaded, 1);
    let r2 = p
        .drain(&Fake(document(41, 3), Action::Unexpected), 1)
        .await
        .unwrap();
    assert_eq!(r.twins + r2.twins, 1);
    let left: Vec<(i32, String)> = rows!(
        &db,
        fetch_all,
        "SELECT account_id,id FROM media WHERE chat_id=7 ORDER BY account_id"
    )
    .unwrap();
    assert_eq!(left, [(1, "v".into()), (2, "v".into())]);
}

#[tokio::test]
async fn disabled_youtube_video_stays_pending_without_an_attempt() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let m = youtube_page(41, 3);
    let p = pass(&db, &cfg);
    let r = p.drain(&Fake(m, Action::Unexpected), 1).await.unwrap();
    assert_eq!(r.skipped, 1);
    assert_eq!(
        p.queue(&mut Report::default()).await.unwrap()[0].attempts,
        0
    );
}

struct Interrupted(tokio::sync::Notify);
impl Source for Interrupted {
    async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
        Ok([(1, Some(document(41, 3)))].into())
    }
}
impl Transfer for Interrupted {
    async fn save(
        &self,
        _: &Download,
        path: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        std::fs::write(path, b"a").unwrap();
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn dropping_inflight_transfer_neither_publishes_partial_bytes_nor_charges() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let interrupted = Interrupted(tokio::sync::Notify::new());
    tokio::select! {
        _ = p.drain(&interrupted,1) => panic!("transfer did not wait"),
        _ = interrupted.0.notified() => {}
    }
    let work = p.queue(&mut Report::default()).await.unwrap();
    assert_eq!((work.len(), work[0].attempts), (1, 0));
    assert!(!cfg.media_path.join("7").exists());
    let report = p
        .drain(&Fake(document(41, 3), Action::Save), 1)
        .await
        .unwrap();
    assert_eq!(report.downloaded, 1);
}

#[tokio::test]
async fn hidden_same_second_edit_and_conflicting_version_leave_old_file_alone() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    sql(
        &db,
        "UPDATE messages SET edit_date='1970-01-01 00:02:00' WHERE account_id=1 AND chat_id=7",
    )
    .await;
    let mut m = document(42, 3);
    m.edit_date = Some(120);
    m.edit_hide = true;
    p.drain(&Fake(m.clone(), Action::Unexpected), 1)
        .await
        .unwrap();
    sql(&db,"INSERT INTO media_versions(account_id,chat_id,message_id,media_id,telegram_file_id,
        type,downloaded,date,captured_at) VALUES(1,7,1,'v','43','document',0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)").await;
    m.edit_hide = false;
    let log = ta_say::capture();
    p.drain(&Fake(m, Action::Unexpected), 1).await.unwrap();
    let line = "WARNING - telegram_archive.db.adapter - Could not keep replaced media as a version; the row is unchanged";
    assert_eq!(log.take().iter().filter(|l| *l == line).count(), 1);
    let state: (String, i32, i64) = rows!(
        &db,
        fetch_one,
        "SELECT telegram_file_id,downloaded,(SELECT COUNT(*) FROM message_versions)
         FROM media WHERE account_id=1 AND id='v'"
    )
    .unwrap();
    assert_eq!(state, ("41".into(), 0, 0));
}

struct Refreshed(AtomicUsize);
impl Source for Refreshed {
    async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
        let file = if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
            41
        } else {
            42
        };
        Ok([(1, Some(document(file, 3)))].into())
    }
}
impl Transfer for Refreshed {
    async fn save(
        &self,
        _: &Download,
        _: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        assert_eq!(self.0.load(Ordering::Relaxed), 1);
        Err(Error::RefreshFile)
    }
}

#[tokio::test]
async fn changed_attachment_on_reference_refresh_is_not_published_or_charged() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let src = Refreshed(AtomicUsize::new(0));
    p.drain(&src, 1).await.unwrap();
    assert_eq!(src.0.load(Ordering::Relaxed), 2);
    let work = p.queue(&mut Report::default()).await.unwrap();
    assert_eq!((work[0].file.as_deref(), work[0].attempts), (Some("41"), 0));
}

// The download link of the same attachment keeps expiring. `stall` makes
// every refresh after the first lookup hang.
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

fn unavailable(tries: usize) -> String {
    format!(
        "WARNING - telegram_archive.telegram_backup - Media still unavailable after {tries} attempt(s) ({}); leaving it for a future backup run",
        ta_capture::reason(&Error::RefreshFile)
    )
}

fn refresh_policy(key: &'static str, value: Option<&'static str>) -> RefreshPolicy {
    RefreshPolicy::from_lookup(|name| (name == key).then_some(value).flatten().map(Into::into))
}

// The retry pass tries a file MEDIA_REFRESH_MAX_ATTEMPTS times, as 9.x's
// pass does through `_process_media` (telegram_backup.py:3052, :4962-4964).
// Each attempt but the last fetches the message again first.
#[tokio::test]
async fn the_retry_pass_tries_a_file_media_refresh_max_attempts_times() {
    for (value, saves, lookups) in [
        (None, 3, 3),
        (Some("5"), 5, 5),
        (Some("1"), 1, 1),
        (Some("0"), 0, 1),
    ] {
        let (dir, db) = fixture().await;
        pending(&db).await;
        let cfg = config(&dir);
        let refresh = refresh_policy("MEDIA_REFRESH_MAX_ATTEMPTS", value);
        let p = refreshing(&db, &cfg, &refresh);
        let source = Expiring {
            saves: AtomicUsize::new(0),
            lookups: AtomicUsize::new(0),
            stall: false,
        };
        let log = ta_say::capture();
        let report = p.drain(&source, 1).await.unwrap();
        let seen = (
            source.saves.load(Ordering::Relaxed),
            source.lookups.load(Ordering::Relaxed),
            report.failed,
        );
        assert_eq!(
            seen,
            (saves, lookups, 1),
            "MEDIA_REFRESH_MAX_ATTEMPTS={value:?}"
        );
        let mut said: Vec<_> = std::iter::once(retrying(1))
            .chain((1..saves).map(|n| format!("INFO - telegram_archive.telegram_backup - Refreshed media reference after a transient error (attempt {n}/{saves}); retrying")))
            .collect();
        if saves > 0 {
            said.push(unavailable(saves));
        }
        let cause = if saves > 0 {
            Error::RefreshFile
        } else {
            Error::Size
        };
        said.push(failed(&ta_capture::reason(&cause)));
        assert_eq!(log.take(), said, "MEDIA_REFRESH_MAX_ATTEMPTS={value:?}");
        let work = p.queue(&mut Report::default()).await.unwrap();
        assert_eq!(work[0].attempts, 1, "MEDIA_REFRESH_MAX_ATTEMPTS={value:?}");
    }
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

fn located(name: &'static str, failures: usize) -> Located {
    Located {
        name,
        failures,
        saves: AtomicUsize::new(0),
        lookups: AtomicUsize::new(0),
    }
}

fn no_backoff() -> RefreshPolicy {
    refresh_policy("BACKOFF_MIN_SECONDS", Some("0"))
}

// The retry pass reaches 9.x's download loop through `_process_media`
// (telegram_backup.py:3052), so a media location error refreshes the
// message, waits and tries the file again (:5039-5065).
#[tokio::test]
async fn a_media_location_error_in_the_retry_pass_refreshes_and_tries_again() {
    for name in ["LOCATION_NOT_AVAILABLE", "LOCATION_INVALID"] {
        let (dir, db) = fixture().await;
        pending(&db).await;
        let cfg = config(&dir);
        let refresh = no_backoff();
        let p = refreshing(&db, &cfg, &refresh);
        let source = located(name, 1);
        let started = std::time::Instant::now();
        let report = p.drain(&source, 1).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(500), "{name}");
        let seen = (
            source.saves.load(Ordering::Relaxed),
            source.lookups.load(Ordering::Relaxed),
            report.downloaded,
            report.failed,
        );
        assert_eq!(seen, (2, 2, 1, 0), "{name}");
    }
}

// A location error on every attempt fails the file and charges one
// attempt, as 9.x raises it after MEDIA_REFRESH_MAX_ATTEMPTS
// (telegram_backup.py:5043-5049, :3052-3100).
#[tokio::test]
async fn a_media_location_error_on_every_attempt_fails_the_file_once() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let refresh = no_backoff();
    let p = refreshing(&db, &cfg, &refresh);
    let source = located("LOCATION_INVALID", usize::MAX);
    let report = p.drain(&source, 1).await.unwrap();
    let seen = (
        source.saves.load(Ordering::Relaxed),
        source.lookups.load(Ordering::Relaxed),
        report.downloaded,
        report.failed,
    );
    assert_eq!(seen, (3, 3, 0, 1));
    let work = p.queue(&mut Report::default()).await.unwrap();
    assert_eq!(work[0].attempts, 1);
}

// A refresh in the retry pass stops at MEDIA_REFRESH_TIMEOUT_SECONDS, as
// 9.x's `_refresh_message_for_media` does (telegram_backup.py:4898-4902).
// The file is then tried again with the reference it has (:4913-4915,
// :5004-5019): 3 attempts and 2 stalled refreshes.
#[tokio::test]
async fn a_stalled_refresh_in_the_retry_pass_stops_at_media_refresh_timeout_seconds() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let refresh = refresh_policy("MEDIA_REFRESH_TIMEOUT_SECONDS", Some("30"));
    let p = refreshing(&db, &cfg, &refresh);
    let source = Expiring {
        saves: AtomicUsize::new(0),
        // The pass has already read the message once.
        lookups: AtomicUsize::new(1),
        stall: true,
    };
    let row = p.queue(&mut Report::default()).await.unwrap().remove(0);
    // The scope `drain` builds for the pass.
    let mut mapping = cfg.clone();
    mapping.media.download_media = true;
    mapping.media.max_media_size_mb = 0;
    mapping.media.download_media_types.clear();
    mapping.media.download_document_mime_types.clear();
    let scope = mapping.for_account(1).unwrap();
    let live = observe(&scope, &cfg.media, &row, &document(41, 3)).unwrap();
    let path = dir.path().join("file");
    // Only the transfer runs on the paused clock. The database is not used.
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let done = tokio::time::timeout(
        Duration::from_secs(3600),
        p.transfer(&source, &scope, &row, &live, &path),
    )
    .await;
    let waited = start.elapsed();
    assert!(matches!(done, Ok(Err(Error::Size))), "{done:?}");
    // Tokio rounds each deadline up to its next millisecond tick.
    assert!(
        waited >= Duration::from_secs(60) && waited < Duration::from_secs(61),
        "{waited:?}"
    );
    assert_eq!(source.saves.load(Ordering::Relaxed), 3);
}

/// A download that never ends.
struct Slow;
impl Source for Slow {
    async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
        panic!("a timeout needs no refresh")
    }
}
impl Transfer for Slow {
    async fn save(
        &self,
        _: &Download,
        _: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        std::future::pending().await
    }
}

/// The pass takes a file that came whole on the last attempt.
#[tokio::test]
async fn a_short_transfer_is_tried_again_in_the_same_pass() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let source = Fake(document(41, 3), Action::Short(2.into()));
    let r = p.drain(&source, 1).await.unwrap();
    assert_eq!((r.downloaded, r.failed), (1, 0));
    assert!(p.queue(&mut Report::default()).await.unwrap().is_empty());
}

/// More bytes than Telegram declared is no download that stopped early.
#[tokio::test]
async fn a_transfer_of_the_wrong_size_is_not_called_short() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let log = ta_say::capture();
    let source = Fake(document(41, 3), Action::TooBig);
    let r = p.drain(&source, 1).await.unwrap();
    assert_eq!(r.failed, 1);
    assert_eq!(
        log.take(),
        [retrying(1), failed(&ta_capture::reason(&Error::Size))]
    );
}

/// A full disk, and a file in the place of the chat folder, have one line with
/// the kind of the error. The file costs one attempt, as before.
#[tokio::test]
async fn a_disk_that_refuses_a_retried_file_is_one_line_with_its_kind() {
    for blocked in [false, true] {
        let (dir, db) = fixture().await;
        pending(&db).await;
        let mut cfg = config(&dir);
        cfg.deduplicate_media = false;
        let source = if blocked {
            std::fs::create_dir_all(&cfg.media_path).unwrap();
            std::fs::write(Path::new(&cfg.media_path).join("7"), b"").unwrap();
            Fake(document(41, 3), Action::Unexpected)
        } else {
            Fake(document(41, 3), Action::Full)
        };
        let p = pass(&db, &cfg);
        let log = ta_say::capture();
        let r = p.drain(&source, 1).await.unwrap();
        assert_eq!((r.downloaded, r.failed), (0, 1));
        let kind = match blocked {
            false => "StorageFull",
            true if cfg!(windows) => "AlreadyExists",
            true => "NotADirectory",
        };
        assert_eq!(
            log.take(),
            [retrying(1), failed(&format!("I/O error ({kind})"))]
        );
        assert_eq!(
            p.queue(&mut Report::default()).await.unwrap()[0].attempts,
            1
        );
    }
}

/// The retry pass and gap fill name the folder that this user cannot write.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_refuses_a_retried_file_is_named_once() {
    use std::os::unix::fs::PermissionsExt;
    for (locked, deduplicate, inside) in [("_shared", true, ""), ("7", false, "a folder in ")] {
        let (dir, db) = fixture().await;
        pending(&db).await;
        let mut cfg = config(&dir);
        cfg.deduplicate_media = deduplicate;
        let folder = Path::new(&cfg.media_path).join(locked);
        std::fs::create_dir_all(&folder).unwrap();
        let mode = |n| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(n)).unwrap();
        };
        mode(0o555);
        let probe = folder.join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            std::fs::remove_file(probe).unwrap();
            eprintln!("skipped: root can write every folder");
            return;
        }
        let source = Fake(document(41, 3), Action::Unexpected);
        let log = ta_say::capture();
        let drained = pass(&db, &cfg).drain(&source, 1).await;
        mode(0o755);
        assert_eq!(drained.unwrap().failed, 1);
        let said = log.take();
        assert_eq!(said.len(), 2, "{said:?}");
        let named = if inside.is_empty() {
            folder
        } else {
            cfg.media_path.clone()
        };
        let start = format!(
            "I/O error (PermissionDenied) in {inside}{}. This program runs as UID ",
            named.display()
        );
        assert!(said[1].starts_with(&failed(&start)), "{said:?}");
    }
}

/// A look that fails only leaves the warning out.
#[tokio::test]
async fn a_failed_look_for_the_kept_version_is_silent() {
    let (dir, db) = fixture().await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    db.close().await;
    let log = ta_say::capture();
    p.unkept("v").await;
    assert_eq!(log.take(), Vec::<String>::new());
}

#[tokio::test]
async fn a_timed_out_download_in_the_retry_pass_logs_each_attempt() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let mut cfg = config(&dir);
    cfg.media.download_timeout_seconds = 10;
    let p = pass(&db, &cfg);
    let row = p.queue(&mut Report::default()).await.unwrap().remove(0);
    let scope = cfg.for_account(1).unwrap();
    let live = observe(&scope, &cfg.media, &row, &document(41, 3)).unwrap();
    // Only the transfer runs on the paused clock. The database is not used.
    tokio::time::pause();
    let log = ta_say::capture();
    let done = p
        .transfer(&Slow, &scope, &row, &live, &dir.path().join("file"))
        .await;
    assert!(matches!(done, Err(Error::Size)), "{done:?}");
    let line = |n| {
        format!(
            "WARNING - telegram_archive.telegram_backup - Media download timed out after 10s (attempt {n}/3); retrying"
        )
    };
    let last = "ERROR - telegram_archive.telegram_backup - Media download timed out after 10s on attempt 3/3; giving up for this run (absorbed FloodWait sleeps count toward DOWNLOAD_TIMEOUT_SECONDS \u{2014} consider raising it on flood-heavy accounts)";
    assert_eq!(
        log.take(),
        [
            line(1),
            line(2),
            last.into(),
            failed("I/O error (TimedOut)")
        ]
    );
}

// What every refresh after the pass's first lookup returns.
enum Refresh {
    Missing,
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
            Refresh::Missing => Ok(Replies::new()),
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

// 9.x's refresh returns None when it finds no message or Telegram fails it
// (telegram_backup.py:4913-4918), and the file is tried again with the old
// reference until MEDIA_REFRESH_MAX_ATTEMPTS runs out (:5004-5019). The
// last failure records the file as not downloaded and spends an attempt.
#[tokio::test]
async fn a_refresh_without_a_message_keeps_the_reference_in_the_retry_pass() {
    let cases: [(&str, Refresh); 4] = [
        ("missing", Refresh::Missing),
        ("deleted", Refresh::Deleted),
        (
            "rpc",
            Refresh::Fails(|| Error::Rpc {
                code: 400,
                name: "MSG_ID_INVALID".into(),
                value: None,
            }),
        ),
        ("disconnected", Refresh::Fails(|| Error::Disconnected)),
    ];
    for (name, refresh) in cases {
        let (dir, db) = fixture().await;
        pending(&db).await;
        let cfg = config(&dir);
        let p = pass(&db, &cfg);
        let source = Unrefreshed {
            refresh,
            saves: AtomicUsize::new(0),
            lookups: AtomicUsize::new(0),
        };
        let log = ta_say::capture();
        let report = p.drain(&source, 1).await.unwrap();
        let seen = (
            source.saves.load(Ordering::Relaxed),
            source.lookups.load(Ordering::Relaxed),
            report.failed,
            report.skipped,
        );
        assert_eq!(seen, (3, 3, 1, 0), "{name}");
        let kept = |n| {
            format!(
                "INFO - telegram_archive.telegram_backup - Could not refresh media reference (attempt {n}/3); retrying anyway"
            )
        };
        assert_eq!(
            log.take(),
            [
                retrying(1),
                kept(1),
                kept(2),
                unavailable(3),
                failed(&ta_capture::reason(&Error::RefreshFile))
            ],
            "{name}"
        );
        let work = p.queue(&mut Report::default()).await.unwrap();
        assert_eq!(work[0].attempts, 1, "{name}");
    }
}

// A refresh that meets a long FloodWait ends this file's transfer before
// another save. It costs the file an attempt, never the run.
#[tokio::test]
async fn a_flood_during_a_refresh_costs_the_file() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let source = Unrefreshed {
        refresh: Refresh::Fails(|| Error::Flood {
            seconds: 4000,
            premium: false,
        }),
        saves: AtomicUsize::new(0),
        lookups: AtomicUsize::new(0),
    };
    let r = p.drain(&source, 1).await.unwrap();
    assert_eq!((r.failed, r.skipped), (1, 0));
    let seen = (
        source.saves.load(Ordering::Relaxed),
        source.lookups.load(Ordering::Relaxed),
    );
    assert_eq!(seen, (1, 2));
    let work = p.queue(&mut Report::default()).await.unwrap();
    assert_eq!(work[0].attempts, 1);
}

// Any other refresh failure still ends the transfer at once.
#[tokio::test]
async fn a_refresh_that_fails_otherwise_still_stops_the_retry_pass() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let source = Unrefreshed {
        refresh: Refresh::Fails(|| Error::Invalid("protocol")),
        saves: AtomicUsize::new(0),
        lookups: AtomicUsize::new(0),
    };
    let _ = p.drain(&source, 1).await;
    assert_eq!(source.saves.load(Ordering::Relaxed), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn repair_completes_cut_files_and_preserves_unrelated_bytes() {
    use std::{fs, os::unix::fs::symlink};
    use ta_media_db::{CheckOptions, check_media};

    struct Movie(Vec<u8>);
    impl Source for Movie {
        async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
            assert_eq!((chat, ids), (7, &[1][..]));
            Ok([(1, Some(document(41, self.0.len() as i64)))].into())
        }
    }
    impl Transfer for Movie {
        async fn save(
            &self,
            _: &Download,
            path: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            fs::write(path, &self.0)?;
            Ok(FileOutcome::Saved {
                bytes: self.0.len() as u64,
            })
        }
    }

    let mut cut = vec![0; 128 * 1024];
    cut[..4].copy_from_slice(&131072_u32.to_be_bytes());
    cut[4..8].copy_from_slice(b"ftyp");
    let mut full = cut.clone();
    full.extend_from_slice(b"\0\0\0\x08moov");
    let movie = Movie(full);
    for (shared, matches) in [(true, true), (false, true), (true, false)] {
        let (dir, db) = fixture().await;
        let cfg = config(&dir);
        let root = &cfg.media_path;
        let chat = root.join("7/41_old.mp4");
        let blob = root.join("_shared/ab/41_old.mp4");
        let alias = root.join("8/alias.mp4");
        for folder in ["7", "8", "_shared/ab"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        if !matches {
            cut[12] = 1;
        }
        if shared {
            fs::write(&blob, &cut).unwrap();
            for link in [&chat, &alias] {
                symlink("../_shared/ab/41_old.mp4", link).unwrap();
            }
        } else {
            fs::write(&chat, &cut).unwrap();
        }
        sql(&db, "DELETE FROM media WHERE account_id<>1 OR id<>'v'").await;
        let hash = hex::encode(Sha256::digest(&cut));
        execute!(
            &db,
            "UPDATE media SET file_name='41_old.mp4',file_path='7/41_old.mp4',
             file_size=$1,content_hash=$2",
            cut.len() as i64,
            &hash
        )
        .unwrap();
        let options = |repair| CheckOptions {
            repair,
            chat_id: None,
        };
        let first = check_media(&db, root, options(true)).await.unwrap();
        assert_eq!((first.truncated, first.refetch), (1, 1));
        let log = ta_say::capture();
        let report = pass(&db, &cfg).drain(&movie, 1).await.unwrap();
        let said = log.take();
        let said: Vec<_> = said
            .iter()
            .filter(|l| l.contains(" media file wh"))
            .collect();
        assert_eq!(
            said,
            [if matches {
                "INFO - telegram_archive.telegram_backup - Replaced a media file whose earlier download had stopped early"
            } else {
                "WARNING - telegram_archive.telegram_backup - Kept a new download beside a cut-short media file whose bytes differ from it"
            }]
        );
        if !matches {
            assert_eq!(fs::read(&chat).unwrap(), cut);
            assert_eq!(fs::read(&alias).unwrap(), cut);
            continue;
        }
        assert_eq!(report.downloaded, 1);
        let state: (i32, i64, String, i32) = rows!(
            &db,
            fetch_one,
            "SELECT downloaded,file_size,content_hash,download_attempts FROM media"
        )
        .unwrap();
        assert_eq!(
            state,
            (
                1,
                movie.0.len() as i64,
                hex::encode(Sha256::digest(&movie.0)),
                0
            )
        );
        assert_eq!(fs::read(&chat).unwrap(), movie.0);
        if shared {
            assert!(chat.is_symlink());
            assert_eq!(fs::read(&alias).unwrap(), movie.0);
            assert_eq!(fs::read(&blob).unwrap(), movie.0);
        }
        let second = check_media(&db, root, options(false)).await.unwrap();
        assert_eq!((second.exit_code(false), second.present), (0, 1));
    }
}

// A retained version of another attachment names the same short file, as a
// complete file. The repair leaves its bytes alone and publishes the new
// download beside it, also when Telegram's name for the file is still the
// name of that shared file.
#[tokio::test]
async fn repair_keeps_a_short_file_that_another_attachment_records_as_complete() {
    use std::fs;
    use ta_media_db::{CheckOptions, check_media};

    struct Movie(Vec<u8>, bool);
    impl Source for Movie {
        async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            let mut m = document(41, self.0.len() as i64);
            // With its file name, the live name is 41_old.mp4 again.
            if self.1
                && let Some(e::MessageMedia::Document(d)) = &mut m.media
                && let Some(e::Document::Document(doc)) = &mut d.document
            {
                doc.attributes.push(
                    t::DocumentAttributeFilename {
                        file_name: "old.mp4".into(),
                    }
                    .into(),
                );
            }
            Ok([(1, Some(m))].into())
        }
    }
    impl Transfer for Movie {
        async fn save(
            &self,
            _: &Download,
            path: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            fs::write(path, &self.0)?;
            Ok(FileOutcome::Saved {
                bytes: self.0.len() as u64,
            })
        }
    }

    // A cut MP4: its first box is whole, and the moov box is missing.
    let mut cut = vec![0; 128 * 1024];
    cut[..4].copy_from_slice(&131072_u32.to_be_bytes());
    cut[4..8].copy_from_slice(b"ftyp");
    let mut full = cut.clone();
    full.extend_from_slice(b"\0\0\0\x08moov");
    for same_name in [false, true] {
        let movie = Movie(full.clone(), same_name);
        let (dir, db) = fixture().await;
        let cfg = config(&dir);
        let root = &cfg.media_path;
        let old = root.join("7/41_old.mp4");
        fs::create_dir_all(root.join("7")).unwrap();
        fs::write(&old, &cut).unwrap();
        sql(&db, "DELETE FROM media WHERE account_id<>1 OR id<>'v'").await;
        let hash = hex::encode(Sha256::digest(&cut));
        execute!(
            &db,
            "UPDATE media SET file_name='41_old.mp4',file_path='7/41_old.mp4',
             file_size=$1,content_hash=$2",
            cut.len() as i64,
            &hash
        )
        .unwrap();
        execute!(
            &db,
            "INSERT INTO media_versions(account_id,chat_id,message_id,media_id,type,telegram_file_id,
             file_path,file_name,file_size,content_hash,downloaded,date,captured_at)
             VALUES(1,7,1,'kept','document','99','7/41_old.mp4','41_old.mp4',$1,$2,1,
             CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)",
            cut.len() as i64,
            &hash
        )
        .unwrap();
        let options = CheckOptions {
            repair: true,
            chat_id: None,
        };
        let checked = check_media(&db, root, options).await.unwrap();
        assert_eq!((checked.truncated, checked.refetch), (1, 1));
        let report = pass(&db, &cfg).drain(&movie, 1).await.unwrap();
        assert_eq!(report.downloaded, 1, "same name: {same_name}");
        assert_eq!(fs::read(&old).unwrap(), cut, "same name: {same_name}");
        let (downloaded, path, name): (i32, String, String) = rows!(
            &db,
            fetch_one,
            "SELECT downloaded,file_path,file_name FROM media WHERE id='v'"
        )
        .unwrap();
        assert_eq!(downloaded, 1);
        assert_ne!(path, "7/41_old.mp4");
        assert_eq!(Path::new(&path).file_name().unwrap().to_str(), Some(&*name));
        assert_eq!(name.starts_with("41_old."), same_name, "{name}");
        assert_eq!(fs::read(root.join(&path)).unwrap(), movie.0);
    }
}

/// Another program locks the archive when the file has arrived.
struct Locked(sqlx::SqlitePool);
impl Source for Locked {
    async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
        Ok([(1, Some(document(41, 3)))].into())
    }
}
impl Transfer for Locked {
    async fn save(
        &self,
        _: &Download,
        path: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        std::fs::write(path, b"abc").unwrap();
        let held = self.0.begin_with("BEGIN IMMEDIATE").await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            held.rollback().await.unwrap();
        });
        Ok(FileOutcome::Saved { bytes: 3 })
    }
}

#[tokio::test]
async fn a_finished_download_is_recorded_after_a_lock_longer_than_one_wait() {
    let dir = tempfile::tempdir().unwrap();
    let file = archive(&format!("sqlite:///{}/archive.db", dir.path().display())).await;
    pending(&file).await;
    let Database::Sqlite(other) = file else {
        unreachable!()
    };
    let options = other.connect_options().as_ref().clone();
    let options = options.busy_timeout(Duration::from_millis(100));
    let db = Database::Sqlite(sqlx::SqlitePool::connect_with(options).await.unwrap());
    let cfg = config(&dir);
    let report = pass(&db, &cfg).drain(&Locked(other), 1).await.unwrap();
    assert_eq!(report.downloaded, 1);
    let (saved, attempts): (i32, i32) = rows!(
        &db,
        fetch_one,
        "SELECT downloaded,download_attempts FROM media WHERE account_id=1 AND id='v'"
    )
    .unwrap();
    assert_eq!((saved, attempts), (1, 0));
}

#[tokio::test]
async fn pending_still_checks_a_hash_recorded_at_the_declared_size() {
    let (dir, db) = fixture().await;
    let cfg = config(&dir);
    let hash = hex::encode(Sha256::digest(b"xyz"));
    execute!(
        &db,
        "UPDATE media SET downloaded=0,content_hash=$1 WHERE account_id=1 AND id='v'",
        &hash
    )
    .unwrap();
    let report = pass(&db, &cfg)
        .drain(&Fake(document(41, 3), Action::Save), 1)
        .await
        .unwrap();
    assert_eq!((report.downloaded, report.failed), (0, 1));
}

/// The state #839 names: a backup kept message 7's file, then an edit
/// replaced the attachment. The real archive writer moves the old row to
/// media_versions and leaves the new current row pending, and its transfer
/// fails, so the row waits for the next run while the cursor has moved on.
/// The retry pass, run once per backup as 9.14.2 runs
/// `_retry_pending_media_downloads` (telegram_backup.py:1954), must fetch
/// that file and keep the old version and its bytes.
struct Replaced {
    transfer: Option<ta_backup::Result<Vec<u8>>>,
    sent: bool,
}

fn sender() -> ta_backup::User {
    ta_backup::User {
        id: 44,
        first_name: "Synthetic".into(),
    }
}

fn start() -> NaiveDateTime {
    DateTime::from_timestamp(1_700_000_000, 0)
        .unwrap()
        .naive_utc()
}

impl ta_backup::Client for Replaced {
    fn history_observed_at(&self) -> NaiveDateTime {
        start()
    }
    async fn dialogs(&mut self, archived: bool) -> ta_backup::Result<Vec<ta_backup::User>> {
        Ok(if archived { vec![] } else { vec![sender()] })
    }
    async fn history(&mut self, _: i64, _: i64) -> ta_backup::Result<()> {
        Ok(())
    }
    async fn next_message(&mut self) -> ta_backup::Result<Option<ta_backup::Message>> {
        Ok((!std::mem::replace(&mut self.sent, true)).then(|| attachment(60, None)))
    }
    async fn download(
        &mut self,
        _: i64,
        _: i64,
        _: &ta_backup::Document,
    ) -> ta_backup::Result<Vec<u8>> {
        self.transfer
            .take()
            .unwrap_or(Err(ta_backup::Error::Client))
    }
    async fn pinned(&mut self, _: i64, _: usize) -> ta_backup::Result<Vec<i64>> {
        Ok(vec![])
    }
    async fn folders(&mut self) -> ta_backup::Result<Vec<ta_backup::Folder>> {
        Ok(vec![])
    }
}

fn attachment(id: i64, edited: Option<NaiveDateTime>) -> ta_backup::Message {
    ta_backup::Message {
        id: 7,
        date: start(),
        sender: sender(),
        text: String::new(),
        reply_to: None,
        edit_date: edited,
        document: Some(ta_backup::Document {
            id,
            name: "attachment.bin".into(),
            size: 3,
            mime_type: "application/octet-stream".into(),
        }),
        reactions: None,
    }
}

struct Live(t::Message);
impl Source for Live {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        assert_eq!((chat, ids), (44, &[7][..]));
        Ok([(7, Some(self.0.clone()))].into())
    }
}
impl Transfer for Live {
    async fn save(
        &self,
        file: &Download,
        path: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        assert_eq!(file.expected_bytes, Some(3));
        std::fs::write(path, b"new").unwrap();
        Ok(FileOutcome::Saved { bytes: 3 })
    }
}

#[tokio::test]
async fn the_retry_pass_downloads_a_row_an_edit_replacement_left_pending() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let cfg = config(&dir);
    let archive = ta_backup::Archive::open(db.clone(), cfg.media_path.clone(), 33, 1, "Synthetic")
        .await
        .unwrap();
    let account = archive.account_id();
    let mut client = Replaced {
        transfer: Some(Ok(b"old".to_vec())),
        sent: false,
    };
    archive
        .sweep(&mut client, start(), 1.try_into().unwrap())
        .await
        .unwrap();
    let edited = start() + chrono::TimeDelta::seconds(10);
    archive
        .listener()
        .dispatch(
            &mut client,
            &sender(),
            ta_backup::Update::Edit(attachment(61, Some(edited))),
            start() + chrono::TimeDelta::hours(1),
        )
        .await
        .unwrap();
    type Row = (String, String, i32, Option<String>);
    let current = "SELECT id,telegram_file_id,downloaded,file_path FROM media
        WHERE account_id=$1 AND chat_id=44 AND message_id=7";
    let left: Row = rows!(&db, fetch_one, current, account).unwrap();
    assert_eq!(left, ("44_7_document_v1".into(), "61".into(), 0, None));
    let version = "SELECT media_id,telegram_file_id,downloaded,file_path FROM media_versions
        WHERE account_id=$1 AND chat_id=44 AND message_id=7";
    let old: Row = rows!(&db, fetch_one, version, account).unwrap();
    assert_eq!((&old.0[..], &old.1[..], old.2), ("44_7_document", "60", 1));

    let mut live = document(61, 3);
    live.id = 7;
    live.peer_id = PeerId::user(44).unwrap().into();
    live.edit_date = Some(i32::try_from(edited.and_utc().timestamp()).unwrap());
    let refresh = RefreshPolicy::from_lookup(|_| None);
    let pass = Pass {
        db: &db,
        account,
        cfg: &cfg,
        skip: &cfg.accounts[0].filters.skip_media_chat_ids,
        refresh: &refresh,
    };
    let report = pass.drain(&Live(live), 1).await.unwrap();
    assert_eq!((report.downloaded, report.failed), (1, 0));
    let done: Row = rows!(&db, fetch_one, current, account).unwrap();
    assert_eq!(
        (&done.0[..], &done.1[..], done.2),
        ("44_7_document_v1", "61", 1)
    );
    let path = done.3.expect("a downloaded row names its file");
    assert!(Path::new(&path).starts_with(&cfg.media_path), "{path}");
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    // The old version and its file are untouched.
    let kept: Row = rows!(&db, fetch_one, version, account).unwrap();
    assert_eq!(kept, old);
    assert_eq!(std::fs::read(old.3.unwrap()).unwrap(), b"old");
    // Nothing is left for the next run.
    assert!(pass.queue(&mut Report::default()).await.unwrap().is_empty());
}

/// The backup's own step after the walk: with a dialog backed up it runs the
/// retry pass, which downloads a row an earlier run left pending; with none,
/// as 9.14.2 returns before `_retry_pending_media_downloads`
/// (telegram_backup.py:1777), it asks Telegram for nothing.
#[tokio::test]
async fn the_backup_retries_pending_media_only_after_backing_up_a_dialog() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let skip = Ids::default();
    let state = "SELECT downloaded,file_path FROM media WHERE account_id=1 AND id='v'";

    let mut none = ta_capture::Report {
        account_id: 1,
        ..Default::default()
    };
    let src = Fake(document(41, 3), Action::Unexpected);
    let ran = super::super::retry_pending(&db, &src, &cfg, 1, &mut none, &skip)
        .await
        .unwrap();
    assert!(!ran);
    assert_eq!(none.downloads, 0);
    let left: (i32, Option<String>) = rows!(&db, fetch_one, state).unwrap();
    assert_eq!(left, (0, None));

    let mut one = ta_capture::Report {
        account_id: 1,
        dialogs: 1,
        ..Default::default()
    };
    let src = Fake(document(41, 3), Action::Save);
    let ran = super::super::retry_pending(&db, &src, &cfg, 1, &mut one, &skip)
        .await
        .unwrap();
    assert!(ran);
    assert_eq!(one.downloads, 1);
    let (saved, path): (i32, Option<String>) = rows!(&db, fetch_one, state).unwrap();
    assert_eq!(saved, 1);
    assert_eq!(std::fs::read(path.unwrap()).unwrap(), b"abc");
}

// 9.x's retry pass takes the video of a preview that also has a cover photo,
// under the photo's id, as its capture does.
#[tokio::test]
async fn a_pending_preview_with_a_cover_photo_and_a_video_gets_the_video() {
    let (dir, db) = fixture().await;
    sql(
        &db,
        "UPDATE media SET downloaded=0,file_path=NULL,file_name=NULL,type='webpage',file_size=NULL
         WHERE account_id=1 AND id='v';",
    )
    .await;
    let cfg = config(&dir);
    let source = Fake(super::super::tests::covered(41, 90), Action::Save);
    let report = pass(&db, &cfg).drain(&source, 1).await.unwrap();
    assert_eq!((report.downloaded, report.failed), (1, 0));
    let row: (String, String, i64, i32, String) = rows!(
        &db,
        fetch_one,
        "SELECT telegram_file_id,mime_type,file_size,downloaded,file_path FROM media WHERE account_id=1 AND id='v'"
    )
    .unwrap();
    assert_eq!((&*row.0, &*row.1, row.2, row.3), ("41", "text/plain", 3, 1));
    assert_eq!(std::fs::read(row.4).unwrap(), b"abc");
}

// The new reference must be for the same video. Another video under the same
// cover photo is not the file that this row asks for.
#[tokio::test]
async fn a_refresh_of_a_covered_preview_accepts_only_the_same_video() {
    struct Renewed(i64, AtomicUsize, AtomicUsize);
    impl Source for Renewed {
        async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            let first = self.1.fetch_add(1, Ordering::Relaxed) == 0;
            let video = if first { 90 } else { self.0 };
            Ok([(1, Some(super::super::tests::covered(41, video)))].into())
        }
    }
    impl Transfer for Renewed {
        async fn save(
            &self,
            _: &Download,
            path: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            if self.2.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(Error::RefreshFile);
            }
            std::fs::write(path, b"abc")?;
            Ok(FileOutcome::Saved { bytes: 3 })
        }
    }
    for (video, saves, downloaded) in [(90, 2, 1), (91, 1, 0)] {
        let (dir, db) = fixture().await;
        pending(&db).await;
        let kind = "UPDATE media SET type='webpage' WHERE account_id=1 AND id='v'";
        sql(&db, kind).await;
        let cfg = config(&dir);
        let source = Renewed(video, AtomicUsize::new(0), AtomicUsize::new(0));
        let report = pass(&db, &cfg).drain(&source, 1).await.unwrap();
        assert_eq!(report.downloaded, downloaded, "{video}");
        assert_eq!(source.2.into_inner(), saves, "{video}");
    }
}

/// One file through the real reader, with limits of 30 seconds.
async fn transferred(source: &Scripted, attempts: &'static str) -> ta_telegram::Result<()> {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let mut cfg = config(&dir);
    cfg.media.download_timeout_seconds = 30;
    let refresh = strict(attempts);
    let p = refreshing(&db, &cfg, &refresh);
    let row = p.queue(&mut Report::default()).await.unwrap().remove(0);
    let scope = cfg.for_account(1).unwrap();
    let live = observe(&scope, &cfg.media, &row, &document(41, 3)).unwrap();
    let mock = Mock::new(|request: &[u8]| source.answer(request));
    let reader = wired(mock.backup(), &cfg);
    p.transfer(&reader, &scope, &row, &live, &dir.path().join("file"))
        .await
}

// 9.x waits as long as MAX_FLOOD_WAIT_SECONDS allows, outside the limits of
// one download and one refresh (telegram_backup.py:4947-4963, :4973-4992).
#[tokio::test]
async fn a_long_wait_in_the_retry_pass_costs_no_attempt_and_sends_nothing() {
    // A download waits 50 seconds inside its own limit, as in 9.x, so its
    // long wait starts above MEDIA_FLOOD_SLEEP_THRESHOLD.
    for seconds in [61, 3600] {
        let source = Scripted::new([("save", wait(seconds)), ("save", None)]);
        let done = transferred(&source, "1").await;
        let waits = source.done();
        assert!(done.is_ok(), "{seconds}: {done:?}");
        assert!(waits.len() == 1 && waits[0] >= seconds.into(), "{waits:?}");
    }
    for seconds in [50, 61, 3600] {
        let source = Scripted::new([
            ("save", Some(Error::RefreshFile)),
            ("lookup", wait(seconds)),
            ("lookup", None),
            ("save", None),
        ]);
        let done = transferred(&source, "2").await;
        let waits = source.done();
        assert!(done.is_ok(), "{seconds}: {done:?}");
        assert!(waits.len() == 1 && waits[0] >= seconds.into(), "{waits:?}");
    }
}

#[tokio::test]
async fn a_wait_above_the_ceiling_or_a_sixth_one_ends_the_transfer() {
    let source = Scripted::new([("save", wait(3601))]);
    let done = transferred(&source, "3").await;
    assert!(source.done().is_empty());
    assert!(matches!(done, Err(Error::Flood { seconds: 3601, .. })));

    // 61 is waited out around the download, 1 and 0 inside it: never both.
    for seconds in [61, 1, 0] {
        let source = Scripted::new((0..6).map(|_| ("save", wait(seconds))));
        let done = transferred(&source, "3").await;
        assert_eq!(source.done().len(), 5, "{seconds}");
        assert!(matches!(done, Err(Error::Flood { .. })));
    }
}

async fn drained(source: &Scripted, threshold: i64) -> (Report, i32) {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let mut cfg = config(&dir);
    cfg.media.media_flood_sleep_threshold = threshold;
    let mock = Mock::new(|request: &[u8]| source.answer(request));
    let report = pass(&db, &cfg)
        .drain(&wired(mock.backup(), &cfg), 1)
        .await
        .unwrap();
    let (attempts,): (i32,) = rows!(
        &db,
        fetch_one,
        "SELECT download_attempts FROM media WHERE account_id=1 AND id='v'"
    )
    .unwrap();
    (report, attempts)
}

#[tokio::test]
async fn repeated_short_waits_for_the_messages_end_after_max_flood_retries() {
    for (seconds, threshold) in [(5, 60), (0, 60), (0, 0)] {
        let source = Scripted::new((0..6).map(|_| ("lookup", wait(seconds))));
        let (r, attempts) = drained(&source, threshold).await;
        assert_eq!(source.done().len(), 5, "{seconds} {threshold}");
        assert_eq!((r.downloaded, r.failed, attempts), (0, 1, 0));
    }
}

// Telegram answers for a deleted message of a private chat without the chat.
// The file is asked for until MEDIA_MAX_DOWNLOAD_ATTEMPTS, not in every run.
#[tokio::test]
async fn a_message_deleted_in_a_private_chat_is_given_up_after_the_attempts() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let mut cfg = config(&dir);
    cfg.media.max_media_download_attempts = 2;
    let requests = AtomicUsize::new(0);
    let mock = Mock::new(|_: &[u8]| {
        requests.fetch_add(1, Ordering::Relaxed);
        Ok(found(t::MessageEmpty {
            id: 1,
            peer_id: None,
        }))
    });
    let reader = wired(mock.backup(), &cfg);
    for (skipped, capped, asked) in [(1, 0, 1), (1, 0, 2), (0, 1, 2)] {
        let r = pass(&db, &cfg).drain(&reader, 1).await.unwrap();
        assert_eq!((r.skipped, r.capped, r.failed), (skipped, capped, 0));
        assert_eq!(requests.load(Ordering::Relaxed), asked);
    }
}

// A stop drops the pass while it waits. Nothing more is asked or charged.
#[tokio::test]
async fn a_stop_ends_a_long_wait_and_costs_no_attempt() {
    let (dir, db) = fixture().await;
    pending(&db).await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let (asked, requests) = (tokio::sync::Notify::new(), AtomicUsize::new(0));
    let mock = Mock::new(|_: &[u8]| {
        requests.fetch_add(1, Ordering::Relaxed);
        asked.notify_one();
        Err((420, "FLOOD_WAIT_3600".into()))
    });
    let reader = wired(mock.backup(), &cfg);
    tokio::select! {
        _ = p.drain(&reader, 1) => panic!("the pass did not wait"),
        _ = asked.notified() => {}
    }
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    let work = p.queue(&mut Report::default()).await.unwrap();
    assert_eq!((work.len(), work[0].attempts), (1, 0));
}

// MAX_FLOOD_WAIT_SECONDS is for the messages. As in 9.x, a download follows
// MEDIA_FLOOD_SLEEP_THRESHOLD alone inside its request.
#[tokio::test]
async fn max_flood_wait_seconds_holds_below_the_media_threshold() {
    const CHILD: &str = "TA_TEST_SHORT_CEILING";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "media::pending::tests::max_flood_wait_seconds_holds_below_the_media_threshold",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("MAX_FLOOD_WAIT_SECONDS", "10")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    let source = Scripted::new([("lookup", wait(50))]);
    let start = std::time::Instant::now();
    let (r, attempts) = drained(&source, 60).await;
    assert!(source.done().is_empty());
    assert!(start.elapsed() < Duration::from_secs(40));
    assert_eq!((r.failed, attempts), (1, 0));

    let source = Scripted::new([("save", wait(20)), ("save", None)]);
    let done = transferred(&source, "1").await;
    assert_eq!(source.done().len(), 1);
    assert!(done.is_ok(), "{done:?}");
}

#[tokio::test(start_paused = true)]
async fn a_short_wait_inside_a_download_goes_on_at_its_offset() {
    use ta_telegram::tl::functions::upload::GetFile;
    const PART: usize = 512 * 1024;
    let offsets = std::sync::Mutex::new(Vec::new());
    let mock = Mock::new(|request: &[u8]| {
        let mut offsets = offsets.lock().unwrap();
        offsets.push(GetFile::from_bytes(&request[4..]).unwrap().offset);
        match offsets.len() {
            1 => Ok(chunk(vec![1; PART])),
            2 => Err((420, "FLOOD_WAIT_5".into())),
            _ => Ok(chunk(vec![2; 3])),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let Some(e::MessageMedia::Document(m)) = document(41, PART as i64 + 3).media else {
        unreachable!()
    };
    let Some(e::Document::Document(d)) = m.document else {
        unreachable!()
    };
    let file = Download::document(&d, 1 << 30).unwrap();
    let path = dir.path().join("file");
    let reader = wired(mock.backup(), &cfg);
    let start = tokio::time::Instant::now();
    let options = DownloadOptions::default();
    let done = waited(60, "download", || reader.save(&file, &path, &options)).await;
    assert!(matches!(done, Ok(FileOutcome::Saved { .. })), "{done:?}");
    assert_eq!(start.elapsed().as_secs(), 5);
    assert_eq!(*offsets.lock().unwrap(), [0, PART as i64, PART as i64]);
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.len() == PART + 3 && bytes[PART - 1..PART + 1] == [1, 2]);
}

/// Three rows in chat 7 and one in chat 8, all pending.
async fn two_chats() -> (tempfile::TempDir, Database) {
    let (dir, db) = fixture().await;
    pending(&db).await;
    sql(
        &db,
        "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
           (1,7,2,CURRENT_TIMESTAMP,0,0),(1,7,3,CURRENT_TIMESTAMP,0,0);
         INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,telegram_file_id) VALUES
           (1,7,2,'v2','document',0,'42'),(1,7,3,'v3','document',0,'43');
         UPDATE media SET downloaded=0,file_path=NULL,file_name=NULL,type='document',file_size=NULL
           WHERE account_id=1;",
    )
    .await;
    (dir, db)
}

/// Chat 7 answers with `seven`. Chat 8 has its file.
struct Seven {
    seven: fn(&[i32]) -> ta_telegram::Result<Replies>,
    saves: AtomicUsize,
}
impl Seven {
    fn new(seven: fn(&[i32]) -> ta_telegram::Result<Replies>) -> Self {
        Self {
            seven,
            saves: AtomicUsize::new(0),
        }
    }
}
impl Source for Seven {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        if chat == 7 {
            return (self.seven)(ids);
        }
        let mut m = document(41, 3);
        m.peer_id = PeerId::user(chat).unwrap().into();
        Ok([(1, Some(m))].into())
    }
}
impl Transfer for Seven {
    // Message 1 of chat 7 comes first.
    async fn save(
        &self,
        _: &Download,
        path: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        if self.saves.fetch_add(1, Ordering::Relaxed) == 0 && (self.seven)(&[1]).is_ok() {
            return Err(wait(4000).unwrap());
        }
        std::fs::write(path, b"abc")?;
        Ok(FileOutcome::Saved { bytes: 3 })
    }
}

async fn attempts(db: &Database) -> Vec<(String, i32, i32)> {
    rows!(
        db,
        fetch_all,
        "SELECT id,downloaded,download_attempts FROM media WHERE account_id=1 ORDER BY id"
    )
    .unwrap()
}

// As in 9.x (telegram_backup.py:3011-3017).
#[tokio::test]
async fn a_long_wait_for_the_messages_costs_only_that_chat() {
    let (dir, db) = two_chats().await;
    let cfg = config(&dir);
    let source = Seven::new(|_| Err(wait(4000).unwrap()));
    let r = pass(&db, &cfg).drain(&source, 1).await.unwrap();
    assert_eq!((r.downloaded, r.skipped, r.failed), (1, 0, 3));
    let row = |id: &str, saved| (id.to_owned(), saved, 0);
    assert_eq!(
        attempts(&db).await,
        [row("v", 0), row("v2", 0), row("v3", 0), row("w", 1)]
    );
}

#[tokio::test]
async fn a_long_wait_for_a_file_costs_only_that_file() {
    let (dir, db) = two_chats().await;
    let cfg = config(&dir);
    let source = Seven::new(|ids| {
        let file = |&id: &i32| {
            let mut m = document(40 + i64::from(id), 3);
            m.id = id;
            (id, Some(m))
        };
        Ok(ids.iter().map(file).collect())
    });
    let r = pass(&db, &cfg).drain(&source, 1).await.unwrap();
    assert_eq!((r.downloaded, r.skipped, r.failed), (3, 0, 1));
    let row = |id: &str, saved, tried| (id.to_owned(), saved, tried);
    assert_eq!(
        attempts(&db).await,
        [
            row("v", 0, 1),
            row("v2", 1, 0),
            row("v3", 1, 0),
            row("w", 1, 0)
        ]
    );
}

// The messages are gone. The attempt of message 2 can not be stored.
#[tokio::test]
async fn an_attempt_that_can_not_be_stored_counts_each_row_once() {
    let (dir, db) = two_chats().await;
    sql(
        &db,
        "CREATE TRIGGER held BEFORE UPDATE ON media WHEN OLD.message_id=2
           BEGIN SELECT RAISE(ABORT,'synthetic'); END;",
    )
    .await;
    let cfg = config(&dir);
    let source = Seven::new(|ids| Ok(ids.iter().map(|&id| (id, None)).collect()));
    source.saves.store(1, Ordering::Relaxed);
    let r = pass(&db, &cfg).drain(&source, 1).await.unwrap();
    assert_eq!((r.downloaded, r.skipped, r.failed), (1, 1, 2));
}

#[tokio::test]
async fn a_wait_for_the_messages_does_not_end_the_retry_pass() {
    let source = Scripted::new([("lookup", wait(61)), ("lookup", None), ("save", None)]);
    let (r, attempts) = drained(&source, 60).await;
    let waits = source.done();
    assert_eq!((r.downloaded, attempts), (1, 0));
    assert!(waits.len() == 1 && waits[0] >= 61, "{waits:?}");
}

// 9.x tries a cut download again within the same attempts
// (telegram_backup.py:4994-5009).
#[tokio::test]
async fn a_short_file_in_the_retry_pass_is_tried_again() {
    let short = || ("save", Some(Error::Short));
    let source = Scripted::new([short(), short(), ("save", None)]);
    let done = transferred(&source, "3").await;
    assert!(done.is_ok(), "{done:?}");
    source.done();

    let source = Scripted::new([short(), short()]);
    assert!(transferred(&source, "2").await.is_err());
    source.done();
}

// Chat 7 sorts first and its rows can not be written. Chat 8 still gets its
// file. A refused session ends the pass at once.
#[tokio::test]
async fn an_archive_error_in_one_chat_leaves_the_others_to_the_retry_pass() {
    struct Chats(Option<fn() -> Error>);
    impl Source for Chats {
        async fn lookup(&self, chat: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            let mut m = document(41, 3);
            m.peer_id = PeerId::user(chat).unwrap().into();
            Ok([(1, Some(m))].into())
        }
    }
    impl Transfer for Chats {
        async fn save(
            &self,
            _: &Download,
            path: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            if let Some(error) = self.0 {
                return Err(error());
            }
            std::fs::write(path, b"abc")?;
            Ok(FileOutcome::Saved { bytes: 3 })
        }
    }
    let (dir, db) = fixture().await;
    pending(&db).await;
    sql(
        &db,
        "UPDATE media SET downloaded=0,file_path=NULL,file_name=NULL,type='document',file_size=NULL
           WHERE account_id=1;
         CREATE TRIGGER held BEFORE UPDATE ON media WHEN OLD.chat_id=7
           BEGIN SELECT RAISE(ABORT,'synthetic'); END;",
    )
    .await;
    let cfg = config(&dir);
    let p = pass(&db, &cfg);
    let r = p.drain(&Chats(None), 1).await.unwrap();
    assert_eq!((r.downloaded, r.failed), (1, 1));
    let left: Vec<(i64, i32)> = rows!(
        &db,
        fetch_all,
        "SELECT chat_id,downloaded FROM media WHERE account_id=1 ORDER BY chat_id"
    )
    .unwrap();
    assert_eq!(left, [(7, 0), (8, 1)]);
    // The next run repairs it.
    sql(&db, "DROP TRIGGER held;").await;
    let ends: [fn() -> Error; 3] = [|| Error::Unauthorized, || Error::Stopped, || Error::Store];
    for error in ends {
        assert!(p.drain(&Chats(Some(error)), 1).await.is_err());
    }
    let r = p.drain(&Chats(None), 1).await.unwrap();
    assert_eq!((r.downloaded, r.failed), (1, 0));
    // A queue that can not be read still ends the run.
    sql(&db, "ALTER TABLE media RENAME TO held").await;
    assert!(p.drain(&Chats(None), 1).await.is_err());
}

/// Another program holds the write lock for all of chat 7. As in 9.16.2
/// (telegram_backup.py:3105-3107), chat 8 still gets its file.
#[tokio::test]
async fn a_lock_that_outlasts_one_chat_leaves_the_next_to_the_retry_pass() {
    struct Busy {
        other: sqlx::SqlitePool,
        held: tokio::sync::Mutex<Option<sqlx::Transaction<'static, sqlx::Sqlite>>>,
    }
    impl Source for Busy {
        async fn lookup(&self, chat: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
            let mut held = self.held.lock().await;
            if chat == 7 {
                *held = Some(self.other.begin_with("BEGIN IMMEDIATE").await.unwrap());
            } else {
                held.take().unwrap().rollback().await.unwrap();
            }
            let mut m = document(41, 3);
            m.peer_id = PeerId::user(chat).unwrap().into();
            Ok([(1, Some(m))].into())
        }
    }
    impl Transfer for Busy {
        async fn save(
            &self,
            _: &Download,
            path: &Path,
            _: &DownloadOptions<'_>,
        ) -> ta_telegram::Result<FileOutcome> {
            std::fs::write(path, b"abc")?;
            Ok(FileOutcome::Saved { bytes: 3 })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.db", dir.path().display());
    let own = archive(&url).await;
    sql(
        &own,
        "UPDATE media SET downloaded=0,file_path=NULL,file_name=NULL,type='document',file_size=NULL
           WHERE account_id=1;",
    )
    .await;
    let db = Database::connect_with_timeout(&url, 0.01).await.unwrap();
    let Database::Sqlite(other) = &own else {
        unreachable!()
    };
    let source = Busy {
        other: other.clone(),
        held: Default::default(),
    };
    let cfg = config(&dir);
    let log = ta_say::capture();
    let r = pass(&db, &cfg).drain(&source, 1).await.unwrap();
    assert_eq!((r.downloaded, r.failed), (1, 1));
    assert_eq!(
        attempts(&db).await,
        [("v".into(), 0, 0), ("w".into(), 1, 0)]
    );
    let line = "ERROR - telegram_archive.telegram_backup - Error retrying pending media for chat: \
        the archive database is locked by another program";
    let said = log.take();
    assert!(said.iter().any(|l| l == line), "{said:?}");
    db.close().await;
    own.close().await;
}

/// The old caption can not be stored as a version, so it stays in the message.
/// The new file is stored, and the edit date leaves the edit to the next check.
async fn a_version_that_fails_costs_only_itself(db: Database, refuse: &'static str) {
    let run = async |statement: &'static str| {
        match &db {
            Database::Sqlite(p) => sqlx::raw_sql(statement).execute(p).await.map(drop),
            Database::Postgres(p) => sqlx::raw_sql(statement).execute(p).await.map(drop),
        }
        .unwrap()
    };
    run("UPDATE accounts SET telegram_user_id=22 WHERE id=1;
         INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES (1,7,'a','private',0);
         INSERT INTO messages(account_id,chat_id,id,date,text,raw_data,is_outgoing,is_pinned)
           VALUES (1,7,1,CURRENT_TIMESTAMP,'prior','{}',0,0);
         INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,telegram_file_id)
           VALUES (1,7,1,'v','document',0,'41');")
    .await;
    run(refuse).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let mut m = document(42, 3);
    m.edit_date = Some(120);
    m.message = "next".into();
    let r = pass(&db, &cfg)
        .drain(&Fake(m, Action::Save), 1)
        .await
        .unwrap();
    assert_eq!((r.downloaded, r.failed), (1, 0));
    let state: (String, i64, i64, i64) = rows!(
        &db,
        fetch_one,
        "SELECT (SELECT text FROM messages WHERE chat_id=7 AND edit_date IS NULL AND raw_data='{}'),
            (SELECT COUNT(*) FROM message_versions),(SELECT COUNT(*) FROM media_versions),
            (SELECT COUNT(*) FROM media WHERE downloaded=1 AND telegram_file_id='42')"
    )
    .unwrap();
    assert_eq!(state, ("prior".into(), 0, 1, 1));
}

#[tokio::test]
async fn a_failed_message_version_costs_only_itself() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let refuse = "CREATE TRIGGER no_version BEFORE INSERT ON message_versions
        BEGIN SELECT RAISE(ABORT,'synthetic'); END";
    a_version_that_fails_costs_only_itself(db, refuse).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_failed_message_version_costs_only_itself_on_postgres() {
    let (_cluster, db) = crate::gaps::tests::people::postgres().await;
    let refuse = "CREATE FUNCTION no_version() RETURNS trigger LANGUAGE plpgsql
        AS 'BEGIN RAISE EXCEPTION ''synthetic''; END';
        CREATE TRIGGER no_version BEFORE INSERT ON message_versions FOR EACH ROW
        EXECUTE FUNCTION no_version()";
    a_version_that_fails_costs_only_itself(db.clone(), refuse).await;
    db.close().await;
}

/// The pass waits for these, so its reader must not say that a later run does.
#[tokio::test]
async fn each_long_wait_of_the_retry_pass_has_one_line_with_the_name_of_9x() {
    const LOG: &str = "telegram_archive.telegram_backup";
    let waited = |line: &str, name: &str| {
        assert!(line.starts_with(&format!("WARNING - {LOG} - FloodWait: sleeping ")));
        assert!(line.contains("(wait=61s, "), "{line}");
        let last = format!("before retrying {name} (retry=1/5)");
        assert!(line.ends_with(&last), "{line}");
    };
    let end = |name| {
        format!(
            "ERROR - {LOG} - FloodWait: required wait 3601s exceeds MAX_FLOOD_WAIT_SECONDS=3600 on {name}"
        )
    };
    let log = ta_say::capture();
    let source = Scripted::new([("lookup", wait(61)), ("lookup", wait(3601))]);
    drained(&source, 60).await;
    assert_eq!(source.done().len(), 1);
    let said = log.take();
    assert_eq!(said.len(), 4, "{said:?}");
    assert_eq!(said[0], retrying(1));
    waited(&said[1], "get_messages");
    assert_eq!(said[2], end("get_messages"));
    let chat = "Cannot access chat for pending media retry: FloodWait of 3601s";
    assert_eq!(said[3], format!("WARNING - {LOG} - {chat}"));

    let source = Scripted::new([("save", wait(61)), ("save", wait(3601))]);
    assert!(transferred(&source, "3").await.is_err());
    assert_eq!(source.done().len(), 1);
    let said = log.take();
    assert_eq!(said.len(), 2, "{said:?}");
    waited(&said[0], "_fetch_media_bytes_bounded");
    assert_eq!(said[1], end("_fetch_media_bytes_bounded"));
}
