// SPDX-License-Identifier: GPL-3.0-or-later
use super::super::{
    Replies,
    tests::{Scripted, fixture, message, sql, wait, wired},
};
use super::*;
use std::{cell::Cell, fs};

#[derive(Default)]
struct Read {
    flood: bool,
    private: bool,
    pictures: Cell<usize>,
}

impl Source for Read {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        assert_eq!(chat, 7);
        if self.private {
            return Err(Error::Rpc {
                code: 400,
                name: "CHANNEL_PRIVATE".into(),
                value: None,
            });
        }
        if self.flood {
            return Err(Error::Flood {
                seconds: 4000,
                premium: false,
            });
        }
        let mut replies = Replies::new();
        for &id in ids {
            match id {
                1 | 2 => {
                    replies.insert(id, None);
                }
                3 => {
                    let mut m = message(id);
                    m.edit_date = Some(60);
                    m.edit_hide = true;
                    m.media = Some(
                        t::MessageMediaGeo {
                            geo: t::GeoPoint {
                                lat: 0.0,
                                long: 1.0,
                                access_hash: 1,
                                accuracy_radius: None,
                            }
                            .into(),
                        }
                        .into(),
                    );
                    replies.insert(id, Some(m));
                }
                4 => {
                    replies.insert(id, Some(message(id)));
                }
                5 => (), // unknown is different from a confirmed deletion
                _ => panic!("unexpected request"),
            }
        }
        Ok(replies)
    }
}

impl maps::Maps for Read {
    async fn picture(&self, _: &t::GeoPoint) -> ta_telegram::Result<Vec<u8>> {
        self.pictures.set(self.pictures.get() + 1);
        Ok(b"\x89PNG\r\n\x1a\ncontent".to_vec())
    }
}

#[tokio::test]
async fn details_preserve_ambiguous_files_and_edits_and_resume_without_overwrites() {
    let (dir, db) = fixture().await;
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("7")).unwrap();
    fs::write(
        root.join("7/card"),
        b"BEGIN:VCARD\nN:Test;Name;;;\nEND:VCARD",
    )
    .unwrap();
    fs::write(root.join("7/unknown"), b"opaque").unwrap();
    sql(&db,r#"INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
        (1,7,2,CURRENT_TIMESTAMP,0,0),(1,7,3,CURRENT_TIMESTAMP,0,0),(1,7,4,CURRENT_TIMESTAMP,0,0),
        (1,7,5,CURRENT_TIMESTAMP,0,0),(1,7,6,CURRENT_TIMESTAMP,0,0);
        UPDATE messages SET raw_data='{"other":"unchanged"}',edit_date='1970-01-01 00:01:00.000000' WHERE id IN (3,4);
        UPDATE messages SET raw_data='broken' WHERE id=6;
        INSERT INTO media(chat_id,message_id,id,type,file_path,downloaded) VALUES
          (7,1,'card','contact','7/card',1),(7,2,'unknown','contact','7/unknown',1),
          (7,3,'map','geo','7/old.bin',1),(7,5,'unanswered','poll','7/unanswered',1),(7,6,'bad','geo','7/malformed',1);"#).await;
    for (apply, flood) in [(true, true), (false, false), (true, false), (true, false)] {
        let mut report = Report::default();
        let source = Read {
            flood,
            ..Read::default()
        };
        let already = root.join("7").read_dir().unwrap().count() > 2;
        Pass {
            db: &db,
            account: 1,
            apply,
            root: Some(root.clone()),
            media: root.clone(),
            download: true,
            skip: Ids::new(),
            attempts: 0,
            requested: false,
            report: &mut report,
        }
        .scan(Some(7), &source)
        .await
        .unwrap();
        let mut output = Vec::new();
        report.render(&mut output, apply).unwrap();
        assert!(!String::from_utf8(output).unwrap().contains("Test"));
        if flood {
            assert_eq!(report.flood, Some(4000));
        } else if !already {
            assert_eq!(
                (
                    report.saved,
                    report.hidden,
                    report.date_changed,
                    report.cleared,
                    report.kept,
                    report.recovered
                ),
                (1, 1, 1, 2, 1, 1)
            );
        } else {
            assert_eq!((report.recovered, report.saved, report.hidden), (0, 0, 0));
        }
        assert_eq!(
            source.pictures.get(),
            usize::from(apply && !flood && !already)
        );
        let (path,): (Option<String>,) = rows!(
            &db,
            fetch_one,
            "SELECT file_path FROM media WHERE id='card'"
        )
        .unwrap();
        assert_eq!(path.is_none(), apply && !flood);
    }
    let (raw, hidden): (String, i32) = rows!(
        &db,
        fetch_one,
        "SELECT raw_data,edit_hide FROM messages WHERE id=3"
    )
    .unwrap();
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["other"], "unchanged");
    assert_eq!(v["geo"]["long"], 1.0);
    assert_eq!(hidden, 1);
    let (map, width, height): (String, i32, i32) = rows!(
        &db,
        fetch_one,
        "SELECT file_name,width,height FROM media WHERE id='map'"
    )
    .unwrap();
    assert!(is_map_preview_name(&map));
    assert_eq!((width, height), (640, 480));
    assert_eq!(
        fs::read(root.join("7").join(map)).unwrap(),
        b"\x89PNG\r\n\x1a\ncontent"
    );
    let (n,):(i64,) = rows!(&db, fetch_one, "SELECT count(*) FROM media WHERE id IN ('unknown','unanswered','bad') AND file_path IS NOT NULL").unwrap();
    assert_eq!(n, 3);
    assert!(root.join("7/card").is_file());
}

#[tokio::test]
async fn details_wait_out_a_flood_wait_below_the_maximum() {
    let (dir, db) = fixture().await;
    let cfg = ta_config::Config::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]).unwrap();
    sql(
        &db,
        "UPDATE messages SET edit_date='1970-01-01 00:01:00.000000',edit_hide=NULL
           WHERE account_id=1 AND chat_id=7;",
    )
    .await;
    for (steps, flood) in [
        (vec![("lookup", wait(50)), ("lookup", None)], None),
        (vec![("lookup", wait(61)), ("lookup", None)], None),
        (vec![("lookup", wait(3601))], Some(3601)),
    ] {
        let answers = Scripted::new(steps);
        let waits = usize::from(flood.is_none());
        let mock = ta_telegram::mock::Mock::new(|request: &[u8]| answers.answer(request));
        let mut report = Report::default();
        Pass {
            db: &db,
            account: 1,
            apply: false,
            root: None,
            media: dir.path().into(),
            download: true,
            skip: Ids::new(),
            attempts: 0,
            requested: false,
            report: &mut report,
        }
        .scan(Some(7), &wired(mock.backup(), &cfg))
        .await
        .unwrap();
        assert_eq!(answers.done().len(), waits);
        assert_eq!((report.flood, report.errors), (flood, 0));
    }
}

/// A 9.x row upgraded with an empty file path still gets its map picture:
/// the stored '' and the missing path name the same row.
#[tokio::test]
async fn an_upgraded_location_with_an_empty_path_links_its_map() {
    let (dir, db) = fixture().await;
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("7")).unwrap();
    sql(
        &db,
        r#"INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
        (1,7,3,CURRENT_TIMESTAMP,0,0);
        INSERT INTO media(chat_id,message_id,id,type,file_path,downloaded) VALUES
          (7,3,'map','geo','',0);"#,
    )
    .await;
    let mut report = Report::default();
    let source = Read::default();
    Pass {
        db: &db,
        account: 1,
        apply: true,
        root: Some(root.clone()),
        media: root.clone(),
        download: true,
        skip: Ids::new(),
        attempts: 0,
        requested: false,
        report: &mut report,
    }
    .scan(Some(7), &source)
    .await
    .unwrap();
    assert_eq!(source.pictures.get(), 1);
    assert_eq!(report.saved, 1);
    let (name,): (Option<String>,) =
        rows!(&db, fetch_one, "SELECT file_name FROM media WHERE id='map'").unwrap();
    assert!(name.as_deref().is_some_and(is_map_preview_name), "{name:?}");
}

/// As 9.14.2: a chat Telegram no longer serves is counted, and its maps stay
/// pending, so they are fetched once the account can read the chat again.
#[tokio::test]
async fn a_refused_chat_leaves_its_maps_pending() {
    let (dir, db) = fixture().await;
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("7")).unwrap();
    sql(
        &db,
        r#"INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned,raw_data) VALUES
        (1,7,3,CURRENT_TIMESTAMP,0,0,'{"geo":{"lat":0.0,"long":1.0}}');
        INSERT INTO media(chat_id,message_id,id,type,downloaded) VALUES (7,3,'map','geo',0);"#,
    )
    .await;
    let mut report = Report::default();
    let source = Read {
        private: true,
        ..Read::default()
    };
    Pass {
        db: &db,
        account: 1,
        apply: true,
        root: Some(root.clone()),
        media: root.clone(),
        download: true,
        skip: Ids::new(),
        attempts: 0,
        requested: false,
        report: &mut report,
    }
    .scan(Some(7), &source)
    .await
    .unwrap();
    assert_eq!((report.unavailable, report.not_served), (1, 1));
    let (reason,): (Option<String>,) = rows!(
        &db,
        fetch_one,
        "SELECT skip_reason FROM media WHERE id='map'"
    )
    .unwrap();
    assert_eq!(reason, None);
}

/// 9.14.2 names the picture os.path.join(MEDIA_PATH, chat, stem)
/// (listener.py:1216-1220, map_preview.py:229), with MEDIA_PATH as
/// configured. A linked media folder keeps its own spelling in the row.
#[cfg(unix)]
#[tokio::test]
async fn a_map_is_recorded_below_the_media_folder_as_configured() {
    let (dir, db) = fixture().await;
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("7")).unwrap();
    let configured = tempfile::tempdir().unwrap();
    let media = configured.path().join("media");
    std::os::unix::fs::symlink(&root, &media).unwrap();
    sql(
        &db,
        r#"INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
        (1,7,3,CURRENT_TIMESTAMP,0,0);
        INSERT INTO media(chat_id,message_id,id,type,file_path,downloaded) VALUES
          (7,3,'map','geo','',0);"#,
    )
    .await;
    let mut report = Report::default();
    Pass {
        db: &db,
        account: 1,
        apply: true,
        root: Some(root.clone()),
        media: media.clone(),
        download: true,
        skip: Ids::new(),
        attempts: 0,
        requested: false,
        report: &mut report,
    }
    .scan(Some(7), &Read::default())
    .await
    .unwrap();
    let (name, path): (String, String) = rows!(
        &db,
        fetch_one,
        "SELECT file_name,file_path FROM media WHERE id='map'"
    )
    .unwrap();
    assert_eq!(path, media.join("7").join(&name).to_str().unwrap());
    assert!(fs::metadata(&path).unwrap().is_file());
}

/// The command stops at this wait, so no other place can log it.
#[tokio::test]
async fn a_long_wait_for_a_map_has_one_line() {
    use maps::Maps;
    use ta_telegram::mock::Mock;
    let root = tempfile::tempdir().unwrap();
    let cfg =
        ta_config::Config::from_map([("BACKUP_PATH", root.path().to_str().unwrap())]).unwrap();
    let point = t::GeoPoint {
        lat: 0.0,
        long: 1.0,
        access_hash: 1,
        accuracy_radius: None,
    };
    let line = |seconds, name| {
        format!(
            "WARNING - telegram_archive.telegram_backup - FloodWait: required wait {seconds}s exceeds the 60s that this pass waits on {name}, leaving it for later"
        )
    };
    // The first request asks for the data center, the second for the map.
    for (first, seconds, name) in [
        (None, 61, "get_config"),
        (
            Some((400, "CONFIG_FAILED".to_owned())),
            3601,
            "_fetch_media_bytes_bounded",
        ),
    ] {
        let flood = (420, format!("FLOOD_WAIT_{seconds}"));
        let replies: Vec<_> = first.into_iter().chain([flood]).collect();
        let left = std::sync::Mutex::new(std::collections::VecDeque::from(replies));
        let mock = Mock::new(|_: &[u8]| Err(left.lock().unwrap().pop_front().unwrap()));
        let log = ta_say::capture();
        let done = wired(mock.backup(), &cfg).picture(&point).await;
        assert!(
            matches!(done, Err(Error::Flood { seconds: s, .. }) if s == seconds),
            "{name}"
        );
        assert!(left.lock().unwrap().is_empty(), "{name}");
        assert_eq!(log.take(), [line(seconds, name)]);
    }
}
