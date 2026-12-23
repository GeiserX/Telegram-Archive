// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::fs;
use ta_config::Config;
use ta_telegram::tl::{Deserializable, Serializable};
use tempfile::TempDir;

pub(super) async fn fixture() -> (TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = archive("sqlite::memory:").await;
    (dir, db)
}

pub(super) async fn archive(url: &str) -> Database {
    let db = Database::connect(url).await.unwrap();
    db.migrate().await.unwrap();
    sql(&db,"UPDATE accounts SET telegram_user_id=22 WHERE id=1;
        INSERT INTO accounts(id,telegram_user_id) VALUES(2,11);
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
          (1,7,'a','private',0),(1,8,'b','private',0),(2,7,'c','private',0);
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
          (1,7,1,CURRENT_TIMESTAMP,0,0),(1,8,1,CURRENT_TIMESTAMP,0,0),(2,7,1,CURRENT_TIMESTAMP,0,0);
        INSERT INTO media(account_id,chat_id,message_id,id,type,file_name,file_path,file_size,downloaded,telegram_file_id) VALUES
          (1,7,1,'v','video','video','7/video',3,1,'41'),
          (1,8,1,'w','video','other','8/other',3,1,'41'),
          (2,7,1,'v','video','video','7/video',3,1,'41');").await;
    db
}

pub(super) async fn sql(db: &Database, statement: &'static str) {
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    sqlx::raw_sql(statement).execute(pool).await.unwrap();
}

pub(super) fn message(id: i32) -> t::Message {
    let mut bytes = vec![0; 8];
    bytes.extend(id.to_bytes());
    bytes.extend(e::Peer::from(PeerId::user(7).unwrap()).to_bytes());
    bytes.extend(51_i32.to_bytes());
    bytes.extend(String::new().to_bytes());
    t::Message::from_bytes(&bytes).unwrap()
}

struct Videos;
impl Source for Videos {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        assert_eq!(chat, 7);
        assert!(!ids.is_empty() && ids.len() <= 100);
        let mut result = Replies::new();
        for &id in ids {
            let mut msg = message(id);
            let mut video = t::DocumentAttributeVideo::from_bytes(&[0; 20]).unwrap();
            video.round_message = id != 2;
            video.w = 320;
            video.h = 320;
            let doc = t::Document {
                id: 41,
                access_hash: 0,
                file_reference: vec![],
                date: 1,
                mime_type: "video/mp4".into(),
                size: 3,
                thumbs: None,
                video_thumbs: None,
                dc_id: 1,
                attributes: vec![video.into()],
            };
            let mut media = t::MessageMediaDocument::from_bytes(&[0; 4]).unwrap();
            media.document = Some(doc.into());
            msg.media = Some(media.into());
            result.insert(id, Some(msg));
        }
        Ok(result)
    }
}

#[tokio::test]
async fn rounds_page_without_rekeying_and_preserve_changed_attachments() {
    let (_dir, db) = fixture().await;
    sql(
        &db,
        "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<101)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        SELECT 1,7,i,CURRENT_TIMESTAMP,0,0 FROM n;
        INSERT INTO media(chat_id,message_id,id,type,downloaded,telegram_file_id)
        SELECT 7,id,'v'||id,'video',0,CASE WHEN id=3 THEN '42' ELSE '41' END
        FROM messages WHERE chat_id=7 AND account_id=1 AND id>1;",
    )
    .await;
    assert_eq!(owner(&db, 11).await.unwrap(), Some(2));
    let mut dry = RoundReport::default();
    rounds(&db, &Videos, 1, Some(7), true, &mut dry)
        .await
        .unwrap();
    assert_eq!((dry.chats, dry.found, dry.changed), (1, 100, 0));
    let mut apply = RoundReport::default();
    rounds(&db, &Videos, 1, Some(7), false, &mut apply)
        .await
        .unwrap();
    assert_eq!((apply.chats, apply.found, apply.changed), (1, 100, 99));
    let untouched: Vec<(i32, i64, i64)> = rows!(&db, fetch_all,
        "SELECT account_id,chat_id,message_id FROM media WHERE type='video' ORDER BY account_id,chat_id,message_id").unwrap();
    assert_eq!(untouched, [(1, 7, 2), (1, 7, 3), (1, 8, 1), (2, 7, 1)]);
    let preserved: (String, String, i32) = rows!(
        &db,
        fetch_one,
        "SELECT file_path,file_name,downloaded FROM media WHERE id='v' AND account_id=1"
    )
    .unwrap();
    assert_eq!(preserved, ("7/video".into(), "video".into(), 1));
}

#[tokio::test]
async fn cleanup_is_opt_in_and_account_scoped() {
    let (dir, db) = fixture().await;
    fs::create_dir_all(dir.path().join("media/7")).unwrap();
    fs::write(dir.path().join("media/7/video"), b"abc").unwrap();
    for (enabled, expected) in [("false", 3), ("true", 2)] {
        let cfg = Config::from_map([
            ("BACKUP_PATH", dir.path().to_str().unwrap()),
            ("SKIP_MEDIA_CHAT_IDS", "7"),
            ("SKIP_MEDIA_DELETE_EXISTING", enabled),
        ])
        .unwrap();
        let report = ta_capture::Report {
            account_id: 1,
            completed: vec![7],
            ..Default::default()
        };
        let scope = cfg.for_account(1).unwrap();
        cleanup(
            &db,
            &cfg,
            &report,
            scope.account,
            &scope.skip_media_chat_ids,
        )
        .await;
        let (count,): (i64,) = rows!(&db, fetch_one, "SELECT count(*) FROM media").unwrap();
        assert_eq!(count, expected);
    }
    let left: Vec<(i32, i64)> = rows!(
        &db,
        fetch_all,
        "SELECT account_id,chat_id FROM media ORDER BY account_id"
    )
    .unwrap();
    assert_eq!(left, [(1, 8), (2, 7)]);
    assert!(dir.path().join("media/7/video").is_file());
}

#[tokio::test]
async fn emoji_rearm_is_limited_to_referenced_retryable_rows() {
    let (_dir, db) = fixture().await;
    sql(
        &db,
        r#"UPDATE messages SET raw_data='{"entities":[{"type":"custom_emoji","document_id":1}]}'
        WHERE account_id=1 AND chat_id=7;
        INSERT INTO reactions(account_id,chat_id,message_id,emoji,count) VALUES
           (1,7,1,'custom_2',1),(1,8,1,'custom_3',1),(2,7,1,'custom_4',1),(1,7,1,'custom_0',1);
        INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash,entities)
           VALUES(1,7,1,CURRENT_TIMESTAMP,'old','[{"type":"custom_emoji","document_id":5}]');
        INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,observed_at,source)
           VALUES(1,7,1,'custom_6',1,CURRENT_TIMESTAMP,'test');
        INSERT INTO custom_emoji(document_id,attempts,skip_reason) VALUES
           (1,3,'failed'),(2,2,NULL),(5,0,'unsupported');"#,
    )
    .await;
    let dry = emoji::prepare(&db, 1, Some(7), false).await.unwrap();
    assert_eq!((dry.collected, dry.saved), (4, 3));
    let (attempts,): (i32,) = rows!(
        &db,
        fetch_one,
        "SELECT attempts FROM custom_emoji WHERE document_id=1"
    )
    .unwrap();
    assert_eq!(attempts, 3);
    emoji::prepare(&db, 1, Some(7), true).await.unwrap();
    let rows: Vec<(i64, i32, Option<String>)> = rows!(
        &db,
        fetch_all,
        "SELECT document_id,attempts,skip_reason FROM custom_emoji ORDER BY document_id"
    )
    .unwrap();
    assert_eq!(
        rows,
        [
            (1, 0, None),
            (2, 2, None),
            (5, 0, Some("unsupported".into())),
            (6, 0, None)
        ]
    );
}

#[tokio::test]
async fn startup_leaves_empty_mount_alone_and_runs_both_passes_before_capture() {
    let dir = tempfile::tempdir().unwrap();
    let env = ta_command::Environment::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]);
    let config = Config::from_map(env.values()).unwrap();
    let root = &config.media_path;
    fs::create_dir(root).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    maintenance(Context {
        config: &config,
        env: &env,
        out: &mut out,
        err: &mut err,
    })
    .await
    .unwrap();
    assert!(ta_media::integrity::visible_media_root(root).is_none());
    with_db(&env, async |db| {
        db.migrate().await.unwrap();
        sql(
            db,
            "INSERT INTO media(id,type,file_path,file_name,downloaded)
            VALUES('sample','photo','7/example.jpg.21.4567','example.jpg',1)",
        )
        .await;
        Ok(())
    })
    .await
    .unwrap();
    fs::create_dir(root.join("_shared")).unwrap();
    fs::create_dir(root.join("7")).unwrap();
    fs::write(root.join("7/example.jpg.21.4567"), b"photo").unwrap();
    fs::write(root.join("_shared/blob"), b"blob").unwrap();
    for expected in [
        // The first pass repairs one name and says so. The second one finds
        // the marker and is silent. Without the marker the third looks again.
        "Media extension repair (#175): 1 repaired, 0 deferred for retry\n",
        "",
        "Media extension repair (#175): nothing to repair\n",
    ] {
        if expected.contains("nothing") {
            fs::remove_file(root.join("_shared/.repaired-175-v2")).unwrap();
        }
        maintenance(Context {
            config: &config,
            env: &env,
            out: &mut out,
            err: &mut err,
        })
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(std::mem::take(&mut err)).unwrap(),
            expected
        );
    }
    assert!(root.join("_shared/.sharded").is_file());
    assert!(root.join("_shared/.repaired-175-v2").is_file());
    assert!(!root.join("_shared/blob").exists());
    assert_eq!(fs::read(root.join("7/example.jpg")).unwrap(), b"photo");
    let report = check(
        Context {
            config: &config,
            env: &env,
            out: &mut out,
            err: &mut err,
        },
        false,
        None,
    )
    .await
    .unwrap();
    assert!(!report.failed(false));
    assert!(!String::from_utf8(out).unwrap().contains("example.jpg"));
}

#[tokio::test]
async fn skip_cleanup_preserves_media_outside_capture() {
    let (dir, db) = fixture().await;
    let cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("CHAT_IDS", "7"),
        ("SKIP_MEDIA_CHAT_IDS", "7,8"),
        ("SKIP_MEDIA_DELETE_EXISTING", "true"),
    ])
    .unwrap();
    let path = cfg.media_path.join("8/other");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"abc").unwrap();
    sql(
        &db,
        "INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
         VALUES (1,8,1,'older',0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
         INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at)
         VALUES (1,'w','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);",
    )
    .await;
    let scope = cfg.for_account(1).unwrap();
    for completed in [vec![], vec![7]] {
        let report = ta_capture::Report {
            account_id: 1,
            completed,
            ..Default::default()
        };
        cleanup(
            &db,
            &cfg,
            &report,
            scope.account,
            &scope.skip_media_chat_ids,
        )
        .await;
    }
    let kept: (i64, i64, i64) = rows!(
        &db,
        fetch_one,
        "SELECT (SELECT count(*) FROM media WHERE account_id=1 AND chat_id=8),
                (SELECT count(*) FROM media_versions),
                (SELECT count(*) FROM media_transcripts)"
    )
    .unwrap();
    assert_eq!(kept, (1, 1, 1));
    assert_eq!(fs::read(path).unwrap(), b"abc");
}

/// As 9.14.2's run_reclassify_round_videos (telegram_backup.py:6393-6422)
/// and run_backfill_details (:6466-6490): with several accounts, one account
/// failing does not skip the others, the command fails only when every
/// account failed, and each failed account is reported by its index. One
/// account's failure still fails the command. Both commands walk their
/// accounts through `turns`.
#[tokio::test]
async fn one_account_failing_does_not_skip_the_other_accounts() {
    for (command, failure) in [
        (
            "reclassify-round-videos",
            "Media database operation failed.",
        ),
        ("backfill-details", "Account shutdown failed."),
    ] {
        let mut ran = vec![];
        let mut err = Vec::new();
        let result = turns(
            &[1, 2],
            &mut err,
            async |i: usize, _: &mut dyn std::io::Write| -> HandlerResult<Turn> {
                ran.push(i);
                if i == 1 {
                    Err(Failure::failed(failure))
                } else {
                    Ok(Turn::Ran(true))
                }
            },
        )
        .await;
        let text = String::from_utf8(err).unwrap();
        assert!(result.is_ok(), "{command}: {text}");
        assert_eq!(ran, [1, 2], "{command}");
        assert!(
            text.contains(&format!("Account 1: {failure}")),
            "{command}: {text}"
        );

        let mut err = Vec::new();
        let result = turns(
            &[1, 2],
            &mut err,
            async |i: usize, _: &mut dyn std::io::Write| -> HandlerResult<Turn> {
                if i == 1 {
                    Ok(Turn::Unresumed)
                } else {
                    Err(Failure::failed(failure))
                }
            },
        )
        .await;
        let text = String::from_utf8(err).unwrap();
        assert!(result.is_err(), "{command}: {text}");
        assert!(text.contains("Account 1: "), "{command}: {text}");
        assert!(
            text.contains(&format!("Account 2: {failure}")),
            "{command}: {text}"
        );

        let mut err = Vec::new();
        let result = turns(
            &[1],
            &mut err,
            async |_: usize, _: &mut dyn std::io::Write| -> HandlerResult<Turn> {
                Err(Failure::failed(failure))
            },
        )
        .await;
        assert!(result.is_err(), "{command}");
    }
}

/// A flood wait stops the remaining accounts even when the shutdown after it
/// failed, and the failed shutdown is still reported.
#[test]
fn a_flood_stops_the_accounts_even_when_shutdown_fails() {
    let mut err = Vec::new();
    let turn = settle(1, &mut err, false, Ok(true), true);
    assert!(matches!(turn, Ok(Turn::Stop)));
    let text = String::from_utf8(err).unwrap();
    assert!(
        text.contains("Account 1: Account shutdown failed."),
        "{text}"
    );
    let mut err = Vec::new();
    assert!(matches!(
        settle(1, &mut err, false, Ok(true), false),
        Err(Failure::Failed(_))
    ));
}

pub(super) fn document(id: i64, size: i64) -> t::Message {
    let mut m = message(1);
    let mut media = t::MessageMediaDocument::from_bytes(&[0; 4]).unwrap();
    media.document = Some(
        t::Document {
            id,
            access_hash: 0,
            file_reference: vec![],
            date: 1,
            mime_type: "text/plain".into(),
            size,
            thumbs: None,
            video_thumbs: None,
            dc_id: 1,
            attributes: vec![],
        }
        .into(),
    );
    m.media = Some(media.into());
    m
}

/// A link preview with a cover photo of 2 bytes and a video of 3 bytes.
pub(super) fn covered(photo: i64, video: i64) -> t::Message {
    let mut m = document(video, 3);
    let Some(e::MessageMedia::Document(d)) = m.media.take() else {
        unreachable!()
    };
    let mut bytes = vec![0; 12];
    bytes.extend("https://example.invalid/clip".to_string().to_bytes());
    bytes.extend(String::new().to_bytes());
    bytes.extend(0_i32.to_bytes());
    let mut page = t::WebPage::from_bytes(&bytes).unwrap();
    page.document = d.document;
    page.photo = Some(
        t::Photo {
            id: photo,
            has_stickers: false,
            access_hash: 0,
            file_reference: vec![],
            date: 0,
            dc_id: 1,
            video_sizes: None,
            sizes: vec![
                t::PhotoSize {
                    r#type: "x".into(),
                    w: 4,
                    h: 2,
                    size: 2,
                }
                .into(),
            ],
        }
        .into(),
    );
    m.media = Some(
        t::MessageMediaWebPage {
            force_large_media: false,
            force_small_media: false,
            manual: false,
            safe: false,
            webpage: page.into(),
        }
        .into(),
    );
    m
}

/// A YouTube link whose preview carries the document.
pub(super) fn youtube_page(id: i64, size: i64) -> t::Message {
    let mut m = document(id, size);
    let Some(e::MessageMedia::Document(d)) = m.media.take() else {
        unreachable!()
    };
    let mut bytes = vec![0; 12];
    bytes.extend("https://youtu.be/sample".to_string().to_bytes());
    bytes.extend(String::new().to_bytes());
    bytes.extend(0_i32.to_bytes());
    let mut page = t::WebPage::from_bytes(&bytes).unwrap();
    page.document = d.document;
    m.media = Some(
        t::MessageMediaWebPage {
            force_large_media: false,
            force_small_media: false,
            manual: false,
            safe: false,
            webpage: page.into(),
        }
        .into(),
    );
    m
}

#[derive(Default)]
struct MissingChannels {
    requests: std::cell::RefCell<Vec<usize>>,
    fail: bool,
    flood: std::cell::Cell<bool>,
}

impl Directory for MissingChannels {
    async fn peer(&self, _: PeerId) -> ta_telegram::Result<Option<ta_telegram::PeerRef>> {
        Ok(None)
    }

    async fn dialogs(
        &self,
        cursor: DialogCursor,
        remaining: usize,
    ) -> ta_telegram::Result<(usize, Option<DialogCursor>)> {
        let mut requests = self.requests.borrow_mut();
        requests.push(remaining.min(100));
        if self.flood.take() {
            return Err(wait(5).unwrap());
        }
        if self.fail {
            return Err(Error::Disconnected);
        }
        Ok((remaining.min(100), (requests.len() < 4).then_some(cursor)))
    }
}

#[tokio::test]
async fn disabled_resolution_never_walks_dialogs() {
    let reader = MediaReader::new(MissingChannels::default(), 0);
    assert!(reader.resolve(-1_000_000_000_007).await.is_err());
    assert!(reader.source.requests.borrow().is_empty());
}

#[tokio::test]
async fn pending_and_verification_share_one_bounded_refresh() {
    let reader = MediaReader::new(MissingChannels::default(), 105);
    for chat in [-1_000_000_000_007, -1_000_000_000_008] {
        assert!(reader.resolve(chat).await.is_err());
    }
    assert_eq!(*reader.source.requests.borrow(), [100, 5]);
}

#[tokio::test]
async fn a_failed_dialog_refresh_is_not_retried() {
    let source = MissingChannels {
        fail: true,
        ..Default::default()
    };
    let reader = MediaReader::new(source, 100);
    for chat in [-1_000_000_000_007, -1_000_000_000_008] {
        assert!(reader.resolve(chat).await.is_err());
    }
    assert_eq!(*reader.source.requests.borrow(), [100]);
}

// The wait is outside the lookup, so the repeated lookup must go on with the
// page that was refused.
#[tokio::test]
async fn a_dialog_refresh_goes_on_after_a_flood_wait() {
    let source = MissingChannels::default();
    source.flood.set(true);
    let reader = MediaReader::new(source, 105);
    let first = reader.resolve(-1_000_000_000_007).await;
    assert!(matches!(first, Err(Error::Flood { .. })));
    let second = reader.resolve(-1_000_000_000_007).await;
    assert!(matches!(second, Err(Error::Invalid(_))));
    assert_eq!(*reader.source.requests.borrow(), [100, 100, 5]);
}

#[path = "../../../../ci/delete_fixture.rs"]
mod delete_fixture;

async fn include_skip_deletes(postgres: bool) {
    use delete_fixture::{CHANNEL, check, config, fixture};
    for id in [-7, CHANNEL] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let db = fixture(postgres, "skip_include", root, id).await;
        // An unrelated chat of the same owner must keep both its row and file.
        const CONTROL: &str = "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
            VALUES(1,-8,'control','group',1);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
            VALUES(1,-8,1,CURRENT_TIMESTAMP,0,0);
            INSERT INTO media(account_id,chat_id,message_id,id,downloaded,file_name,file_path)
            VALUES(1,-8,1,'keep',1,'keep','-8/keep');";
        match &db {
            Database::Sqlite(pool) => {
                sqlx::raw_sql(CONTROL).execute(pool).await.unwrap();
            }
            Database::Postgres(pool) => {
                sqlx::raw_sql(CONTROL).execute(pool).await.unwrap();
            }
        }
        fs::create_dir_all(root.join("-8")).unwrap();
        fs::write(root.join("-8/keep"), b"control").unwrap();
        let exact = id.to_string();
        // Account 2 names the real group in the include list but a user in the skip list.
        // Account 1 requests the same group using the bare number and skips it exactly.
        for (account, include) in [(2, exact.as_str()), (1, "7")] {
            let mut cfg = config(
                root,
                "SKIP_MEDIA_CHAT_IDS",
                id,
                "7",
                ("GLOBAL_INCLUDE_CHAT_IDS", include),
            );
            cfg.media.download_media = true;
            let report = ta_capture::Report {
                account_id: account,
                completed: vec![id],
                ..Default::default()
            };
            for enabled in [false, true] {
                cfg.media.skip_media_delete_existing = enabled;
                let mut scope = cfg.for_account(account as usize).unwrap();
                scope.normalize_filter_ids(&Ids::from([id]));
                assert!(
                    scope.should_backup_chat(id, ta_config::ChatKind::default()),
                    "the skipped chat left the backup with GLOBAL_INCLUDE_CHAT_IDS={include}"
                );
                assert_eq!(scope.should_download_media_for_chat(id), account == 2);
                let resolved = skipped(&db, account, scope.account).await.unwrap();
                cleanup(&db, &cfg, &report, scope.account, &resolved).await;
                check(
                    &db,
                    root,
                    id,
                    if enabled && account == 1 { 1 } else { 2 },
                    2,
                )
                .await;
                let (kept,): (i64,) = rows!(
                    &db,
                    fetch_one,
                    "SELECT count(*) FROM media WHERE account_id=1 AND chat_id=-8 AND id='keep'"
                )
                .unwrap();
                assert_eq!(kept, 1);
                assert!(root.join("-8/keep").is_file());
            }
        }
    }
}

async fn exact_skip_deletes(postgres: bool) {
    use delete_fixture::{CHANNEL, check, config, fixture};
    include_skip_deletes(postgres).await;
    for (id, other) in [(-7, "7"), (CHANNEL, "7"), (7, "-7")] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let db = fixture(postgres, "skip_media", root, id).await;
        let exact = id.to_string();
        let both = format!("{other},{id}");
        for (extra, skip) in [
            (("CHAT_IDS", other), true),
            (("CHAT_IDS", both.as_str()), false),
            (("CHAT_IDS", exact.as_str()), false),
            (("PRIORITY_CHAT_IDS", exact.as_str()), false),
            (("GROUPS_INCLUDE_CHAT_IDS", exact.as_str()), false),
        ] {
            let mut cfg = config(root, "SKIP_MEDIA_CHAT_IDS", id, other, extra);
            for enabled in [false, true, true] {
                cfg.media.skip_media_delete_existing = enabled;
                let scope = cfg.for_account(2).unwrap();
                let report = ta_capture::Report {
                    account_id: 2,
                    completed: vec![id],
                    ..Default::default()
                };
                let resolved = skipped(&db, report.account_id, scope.account)
                    .await
                    .unwrap();
                cleanup(&db, &cfg, &report, scope.account, &resolved).await;
                check(&db, root, id, 2, 2).await;
                assert_eq!(resolved.contains(&id), skip, "{extra:?}");
            }
        }
        // Discovery may admit this exact skip via a differently written
        // CHAT_IDS. Only the skip list authorizes media deletion.
        let mut cfg = config(root, "SKIP_MEDIA_CHAT_IDS", id, other, ("CHAT_IDS", other));
        // As in 9.x, a chat that failed after its row was saved loses its media
        // too, but never one whose row could not be saved.
        for (completed, unfinished, enabled, left) in [
            (vec![id], vec![], false, 2),
            (vec![], vec![], true, 2),
            (vec![], vec![id], true, 1),
        ] {
            let report = ta_capture::Report {
                account_id: 1,
                completed,
                unfinished,
                ..Default::default()
            };
            cfg.media.skip_media_delete_existing = enabled;
            let mut scope = cfg.for_account(1).unwrap();
            scope.normalize_filter_ids(&Ids::from([id]));
            assert!(!scope.should_download_media_for_chat(id));
            let resolved = skipped(&db, report.account_id, scope.account)
                .await
                .unwrap();
            cleanup(&db, &cfg, &report, scope.account, &resolved).await;
            check(&db, root, id, left, 2).await;
        }
    }
}

#[tokio::test]
async fn sqlite_exact_skip_deletes() {
    if !delete_fixture::inspect_warnings(
        "media::tests::sqlite_exact_skip_deletes",
        "SKIP_MEDIA_DELETE_EXISTING",
        6,
    ) {
        exact_skip_deletes(false).await;
    }
}
#[tokio::test]
#[ignore = "requires the private databases from ci/integration.sh"]
async fn postgres_exact_skip_deletes() {
    exact_skip_deletes(true).await;
}

#[tokio::test]
async fn protection_warning_counts_only_completed_chats_with_media() {
    const CHILD: &str = "TA_TEST_SKIPPED_MEDIA_COUNT";
    if std::env::var_os(CHILD).is_some() {
        let (root, db) = fixture().await;
        let mut cfg = Config::from_map([
            ("SKIP_MEDIA_CHAT_IDS", "-7,-8,-9"),
            ("SKIP_MEDIA_DELETE_EXISTING", "true"),
        ])
        .unwrap();
        cfg.media_path = root.path().to_owned();
        let scope = cfg.for_account(1).unwrap();
        let report = ta_capture::Report {
            account_id: 1,
            completed: vec![7, 9],
            ..Default::default()
        };
        cleanup(&db, &cfg, &report, scope.account, &Ids::from([7, 8, 9])).await;
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "media::tests::protection_warning_counts_only_completed_chats_with_media",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(
        err.matches("kept media for 1 ").count(),
        1,
        "overstated protected media: {err}"
    );
}

/// Telegram's answers in the order the pass must ask for them. After a
/// FloodWait the clock stops until the next request, so a test never sleeps
/// for real and `waits` holds how long the pass kept quiet.
pub(super) struct Scripted {
    steps: std::sync::Mutex<std::collections::VecDeque<(&'static str, Option<Error>)>>,
    flooded: std::sync::Mutex<Option<tokio::time::Instant>>,
    pub waits: std::sync::Mutex<Vec<u64>>,
}

pub(super) fn wait(seconds: u32) -> Option<Error> {
    Some(Error::Flood {
        seconds,
        premium: false,
    })
}

impl Scripted {
    pub fn new(steps: impl IntoIterator<Item = (&'static str, Option<Error>)>) -> Self {
        Self {
            steps: std::sync::Mutex::new(steps.into_iter().collect()),
            flooded: Default::default(),
            waits: Default::default(),
        }
    }

    fn step(&self, call: &str) -> ta_telegram::Result<()> {
        if let Some(at) = self.flooded.lock().unwrap().take() {
            self.waits.lock().unwrap().push(at.elapsed().as_secs());
            tokio::time::resume();
        }
        let (expected, error) = self.steps.lock().unwrap().pop_front().expect(call);
        assert_eq!(call, expected);
        // A stopped clock would also end the next database call.
        let last = self.steps.lock().unwrap().is_empty();
        if matches!(error, Some(Error::Flood { .. })) && !last {
            tokio::time::pause();
            *self.flooded.lock().unwrap() = Some(tokio::time::Instant::now());
        }
        error.map_or(Ok(()), Err)
    }

    /// The same answers on the wire, below the real reader and its waits.
    pub fn answer(&self, request: &[u8]) -> Result<Vec<u8>, (i32, String)> {
        use ta_telegram::tl::{Identifiable, functions::upload::GetFile};
        let file = request[..4] == GetFile::CONSTRUCTOR_ID.to_le_bytes();
        match self.step(if file { "save" } else { "lookup" }) {
            Err(Error::Flood { seconds, .. }) => Err((420, format!("FLOOD_WAIT_{seconds}"))),
            Err(Error::RefreshFile) => Err((400, "FILE_REFERENCE_EXPIRED".into())),
            // Telegram stops before the declared 3 bytes.
            Err(Error::Short) if file => Ok(chunk(b"a".to_vec())),
            Err(e) => panic!("{e}"),
            Ok(()) if file => Ok(chunk(b"abc".to_vec())),
            Ok(()) => Ok(found(document(41, 3))),
        }
    }

    /// Every answer was asked for. Returns the waits and starts the clock.
    pub fn done(&self) -> Vec<u64> {
        assert!(self.steps.lock().unwrap().is_empty());
        if self.flooded.lock().unwrap().take().is_some() {
            tokio::time::resume();
        }
        self.waits.lock().unwrap().clone()
    }
}

pub(super) fn chunk(bytes: Vec<u8>) -> Vec<u8> {
    e::upload::File::File(t::upload::File {
        r#type: e::storage::FileType::FileUnknown,
        mtime: 0,
        bytes,
    })
    .to_bytes()
}

pub(super) fn found(message: impl Into<e::Message>) -> Vec<u8> {
    e::messages::Messages::Messages(t::messages::Messages {
        messages: vec![message.into()],
        topics: vec![],
        chats: vec![],
        users: vec![],
    })
    .to_bytes()
}

/// The reader of the media passes, on `source` instead of a network.
pub(super) fn wired<'a>(source: Backup<'a>, cfg: &Config) -> Reader<'a> {
    Reader::new(pending::reader(source, cfg), 0)
}

impl Source for Scripted {
    async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
        self.step("lookup")?;
        Ok([(1, Some(document(41, 3)))].into())
    }
}

impl pending::Transfer for Scripted {
    async fn save(
        &self,
        _: &ta_telegram::Download,
        path: &std::path::Path,
        _: &ta_telegram::DownloadOptions<'_>,
    ) -> ta_telegram::Result<ta_telegram::FileOutcome> {
        self.step("save")?;
        std::fs::write(path, b"abc")?;
        Ok(ta_telegram::FileOutcome::Saved { bytes: 3 })
    }
}

/// One attempt per file, and limits far below the waits: a wait that spends
/// an attempt or runs inside a limit fails the file.
pub(super) fn strict(attempts: &'static str) -> ta_capture::RefreshPolicy {
    ta_capture::RefreshPolicy::from_lookup(|name| {
        let value = match name {
            "MEDIA_REFRESH_MAX_ATTEMPTS" => attempts,
            "MEDIA_REFRESH_TIMEOUT_SECONDS" => "30",
            _ => return None,
        };
        Some(value.into())
    })
}

/// The end of a backup in 9.16.0's words: how long it took, what is new and
/// the stored totals. A run before the first totals leaves only those out.
#[tokio::test]
async fn a_finished_backup_logs_its_duration_and_totals() {
    let (_dir, db) = fixture().await;
    let rule = "=".repeat(60);
    let log = ta_say::capture();
    let said = async || {
        finished(&db, 1.5, 4).await;
        log.take()
    };
    let lines = |parts: &[&[&str]]| {
        parts
            .concat()
            .iter()
            .map(|l| format!("INFO - telegram_archive.telegram_backup - {l}"))
            .collect::<Vec<_>>()
    };
    let start = [
        &*rule,
        "Backup completed successfully!",
        "Duration: 1.50 seconds",
        "New messages: 4",
    ];
    assert_eq!(said().await, lines(&[&start, &[&*rule]]));
    ta_viewer_stats::calculate_and_store_statistics(&db, None)
        .await
        .unwrap();
    let totals = [
        "Total chats: 3",
        "Total messages: 3",
        "Total media files: 3",
        "Total storage: 0.0 MB",
        &*rule,
    ];
    assert_eq!(said().await, lines(&[&start, &totals]));
}

/// 9.16.0 counts the custom emoji of a run, says a flood wait and why a pass
/// failed, and is silent when no emoji waited.
#[test]
fn the_custom_emoji_pass_logs_its_counts() {
    use ta_assets::emoji::Counts;
    let log = ta_say::capture();
    emoji_done(Ok(Counts::default()));
    assert!(log.take().is_empty());
    emoji_done(Ok(Counts {
        asked: 9,
        saved: 1,
        present: 2,
        unavailable: 1,
        unsupported: 1,
        oversize: 1,
        failed: 3,
        deferred: 4,
        flood: Some(30),
    }));
    emoji_done(Err(sqlx::Error::PoolClosed));
    let failed = format!(
        "WARNING - telegram_archive.telegram_backup - Custom emoji fetch failed: {}",
        ta_backup::Error::from(sqlx::Error::PoolClosed)
    );
    assert_eq!(
        log.take(),
        [
            "INFO - telegram_archive.telegram_backup - Custom emoji: 1 saved, 2 already there, 1 unavailable, 2 skipped, 3 failed, 4 deferred",
            "WARNING - telegram_archive.telegram_backup - Custom emoji paused for 30s after a FloodWait; next run",
            &failed,
        ]
    );
}

// As in 9.x (telegram_backup.py:4759, :4930), a failed clean-up costs only
// its chat, or only the YouTube videos.
#[tokio::test]
async fn a_failed_cleanup_costs_only_itself() {
    const CHILD: &str = "TA_TEST_FAILED_CLEANUP";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "media::tests::a_failed_cleanup_costs_only_itself",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        for line in [
            "Error cleaning up existing media for chat: ",
            "Could not scan for YouTube link-preview videos: ",
        ] {
            assert_eq!(err.matches(line).count(), 1, "{line}: {err}");
        }
        return;
    }
    let (dir, db) = fixture().await;
    sql(
        &db,
        r#"UPDATE messages SET raw_data='{"webpage":{"url":"https://youtu.be/synthetic"}}'
            WHERE account_id=1 AND chat_id=7;
        UPDATE media SET type='webpage',mime_type='video/mp4' WHERE account_id=1 AND chat_id=7;
        CREATE TRIGGER kept BEFORE DELETE ON media WHEN OLD.account_id=1 AND OLD.chat_id=7
            BEGIN SELECT RAISE(ABORT,'synthetic'); END;"#,
    )
    .await;
    let mut cfg = Config::from_map([
        ("SKIP_MEDIA_CHAT_IDS", "7,8"),
        ("SKIP_MEDIA_DELETE_EXISTING", "true"),
    ])
    .unwrap();
    cfg.media_path = dir.path().to_owned();
    fs::create_dir_all(dir.path().join("8")).unwrap();
    fs::write(dir.path().join("8/other"), b"abc").unwrap();
    let scope = cfg.for_account(1).unwrap();
    let report = ta_capture::Report {
        account_id: 1,
        completed: vec![7, 8],
        ..Default::default()
    };
    cleanup_youtube(&db, &cfg, 22).await;
    cleanup(&db, &cfg, &report, scope.account, &Ids::from([7, 8])).await;
    let left: Vec<(i32, i64)> = rows!(
        &db,
        fetch_all,
        "SELECT account_id,chat_id FROM media ORDER BY account_id"
    )
    .unwrap();
    assert_eq!(left, [(1, 7), (2, 7)]);
}

/// The first backup of an old archive, whose account 1 has no owner yet, also
/// runs the two clean-ups. An unknown second login cleans nothing there.
#[tokio::test]
async fn the_first_backup_of_an_old_archive_runs_the_clean_ups() {
    for (index, left) in [(1, 1), (2, 3)] {
        let (dir, db) = fixture().await;
        sql(
            &db,
            r#"UPDATE accounts SET telegram_user_id=NULL WHERE id=1;
            UPDATE messages SET raw_data='{"webpage":{"url":"https://youtu.be/synthetic"}}'
                WHERE account_id=1 AND chat_id=7;
            UPDATE media SET type='webpage',mime_type='video/mp4' WHERE account_id=1 AND chat_id=7;
            UPDATE media SET type='voice' WHERE account_id=1 AND chat_id=8;
            INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,downloaded)
                VALUES(1,8,1,'x','audio','8/other',1);"#,
        )
        .await;
        let mut cfg = Config::from_map([
            ("YOUTUBE_VIDEOS_DELETE_EXISTING", "true"),
            ("DOWNLOAD_YOUTUBE_VIDEOS", "false"),
        ])
        .unwrap();
        cfg.media_path = dir.path().to_owned();
        // An empty media folder can be a disk that is not mounted: nothing goes.
        fs::create_dir_all(dir.path().join("8")).unwrap();
        fs::write(dir.path().join("8/other"), b"abc").unwrap();
        let input = ta_config::AccountConfig {
            index,
            ..cfg.for_account(1).unwrap().account.clone()
        };
        clean_first(&db, &cfg, &input, 33).await;
        let rows: Vec<(i64,)> = rows!(
            &db,
            fetch_all,
            "SELECT chat_id FROM media WHERE account_id=1"
        )
        .unwrap();
        assert_eq!(rows.len(), left, "login {index}");
        assert!(owner(&db, 33).await.unwrap().is_some());
    }
}

/// The rows that 9.16.0 leaves from the same start (twins.json), run twice.
async fn voice_twins_as_9x(db: &Database) {
    let seed = include_str!("twins.sql");
    match db {
        Database::Sqlite(pool) => sqlx::raw_sql(seed).execute(pool).await.map(drop),
        Database::Postgres(pool) => sqlx::raw_sql(seed).execute(pool).await.map(drop),
    }
    .unwrap();
    let expected: serde_json::Value = serde_json::from_str(include_str!("twins.json")).unwrap();
    for _ in 0..2 {
        // Telegram user 21 is account 1. User 99 has no account.
        remove_voice_twins(db, 99).await;
        remove_voice_twins(db, 21).await;
        type Row = (i32, i64, i64, String, String, Option<String>, i32);
        let media: Vec<Row> = rows!(
            db,
            fetch_all,
            "SELECT account_id,chat_id,message_id,id,type,file_path,downloaded
             FROM media ORDER BY account_id,id"
        )
        .unwrap();
        assert_eq!(serde_json::json!(media), expected["media"]);
        let transcripts: Vec<(i32, String, String)> = rows!(
            db,
            fetch_all,
            "SELECT account_id,media_id,status FROM media_transcripts ORDER BY id"
        )
        .unwrap();
        assert_eq!(serde_json::json!(transcripts), expected["transcripts"]);
    }
    // A failure is only logged.
    db.close().await;
    remove_voice_twins(db, 21).await;
}

#[tokio::test]
async fn duplicate_voice_rows_go_as_in_9x() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    voice_twins_as_9x(&db).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn duplicate_voice_rows_go_as_in_9x_on_postgres() {
    let (_cluster, db) = crate::gaps::tests::people::postgres().await;
    voice_twins_as_9x(&db).await;
}
