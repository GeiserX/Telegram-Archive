// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::tests::{archive, unexpected, write};
use ta_config::Config;
use ta_telegram::tl::{Deserializable, Serializable};

#[cfg(unix)]
mod refused;

async fn fixture(root: &Path) -> (Database, sqlx::SqlitePool, Config) {
    let (db, pool) = archive().await;
    sqlx::raw_sql(
        "INSERT OR REPLACE INTO accounts(id,telegram_user_id) VALUES(1,101),(2,102);
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
        (1,7,'one','private',11),(2,7,'two','private',12),
        (1,-7,'group','group',13),(1,-1000000000007,'channel','group',14);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut cfg = Config::from_map([
        ("DOWNLOAD_MEDIA", "false"),
        ("SKIP_MEDIA_CHAT_IDS", "7,-7"),
        ("LISTEN_NEW_MESSAGES_MEDIA", "false"),
    ])
    .unwrap();
    cfg.media_path = root.into();
    (db, pool, cfg)
}

fn user(photo: Option<i64>) -> t::User {
    let mut bytes = vec![0; 8];
    bytes.extend(7_i64.to_bytes());
    let mut u = t::User::from_bytes(&bytes).unwrap();
    u.photo = photo.map(|photo_id| {
        t::UserProfilePhoto {
            has_video: false,
            personal: true,
            photo_id,
            dc_id: 3,
            stripped_thumb: None,
        }
        .into()
    });
    u
}

fn avatar(photo: Option<i64>) -> Avatar {
    Avatar::user(&user(photo)).unwrap()
}

fn channel(photo: Option<i64>) -> t::Channel {
    let mut bytes = vec![0; 8];
    bytes.extend(7_i64.to_bytes());
    bytes.extend("New title".to_string().to_bytes());
    bytes.extend(e::ChatPhoto::Empty.to_bytes());
    bytes.extend(1_i32.to_bytes());
    let mut c = t::Channel::from_bytes(&bytes).unwrap();
    c.megagroup = true;
    c.username = Some("group".into());
    if let Some(photo_id) = photo {
        c.photo = t::ChatPhoto {
            has_video: false,
            photo_id,
            dc_id: 2,
            stripped_thumb: None,
        }
        .into();
    }
    c
}

#[tokio::test]
async fn independent_sightings_replay_switch_back_removal_and_missing_owner() {
    let dir = tempfile::tempdir().unwrap();
    let (db, pool, cfg) = fixture(dir.path()).await;
    let scope = cfg.for_account(1).unwrap();
    let a = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    let b = Capture {
        account: 2,
        owner: 102,
        ..a
    };
    a.dialog(avatar(None), unexpected).await.unwrap();
    a.dialog(avatar(Some(45)), async |req, target| {
        assert_eq!(req.dc, Some(3));
        let e::InputFileLocation::InputPeerPhotoFileLocation(p) = &req.location else {
            panic!()
        };
        assert!(!p.big);
        assert_eq!(p.photo_id, 45);
        assert_eq!(PeerRef::from(&p.peer).id, PeerId::user(7).unwrap());
        write(req, target).await
    })
    .await
    .unwrap();
    a.dialog(avatar(Some(45)), unexpected).await.unwrap();
    b.dialog(avatar(Some(45)), unexpected).await.unwrap();
    a.dialog(avatar(Some(46)), write).await.unwrap();
    a.dialog(avatar(Some(45)), unexpected).await.unwrap();
    let mut empty = user(None);
    empty.photo = Some(e::UserProfilePhoto::Empty);
    a.dialog(Avatar::user(&empty).unwrap(), unexpected)
        .await
        .unwrap();
    a.dialog(avatar(None), unexpected).await.unwrap();
    Capture { owner: 102, ..a }
        .dialog(avatar(Some(88)), unexpected)
        .await
        .unwrap();
    b.dialog(Avatar::channel(&channel(Some(88))).unwrap(), unexpected)
        .await
        .unwrap();
    let history: Vec<(i32, Option<i64>)> = sqlx::query_as(
        "SELECT account_id,photo_id FROM avatar_history ORDER BY seen_at DESC,id DESC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        history,
        [
            (1, None),
            (1, Some(45)),
            (1, Some(46)),
            (2, Some(45)),
            (1, Some(45))
        ]
    );
    let rows: Vec<(String,Option<i64>,i64)> = sqlx::query_as(
        "SELECT ref,avatar_photo_id,last_synced_message_id FROM chats WHERE id=7 ORDER BY account_id")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(
        rows,
        [("one".into(), None, 11), ("two".into(), Some(45), 12)]
    );
    assert_eq!(
        fs::read_dir(dir.path().join("avatars/users"))
            .unwrap()
            .count(),
        2
    );
}

// The caller admits the dialog. A followed supergroup is admitted even when
// the chat filters alone would skip it, so its avatar sighting must be kept.
#[tokio::test]
async fn an_admitted_chat_outside_the_filters_keeps_its_sighting() {
    let dir = tempfile::tempdir().unwrap();
    let (db, pool, cfg) = fixture(dir.path()).await;
    let mut scope = cfg.for_account(1).unwrap();
    scope.filters.global.exclude_ids.insert(-1000000000007);
    let a = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    a.dialog(Avatar::channel(&channel(Some(88))).unwrap(), write)
        .await
        .unwrap();
    let history: Vec<(i32, Option<i64>)> =
        sqlx::query_as("SELECT account_id,photo_id FROM avatar_history")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(history, [(1, Some(88))]);
}

#[test]
fn partial_entities_cannot_clear_or_download() {
    let mut u = user(None);
    u.min = true;
    assert!(Avatar::user(&u).is_none());
    let mut c = channel(None);
    c.min = true;
    assert!(Avatar::channel(&c).is_none());
}

#[tokio::test]
async fn history_failure_isolated_retry_empty_and_preserve_race_winner() {
    let dir = tempfile::tempdir().unwrap();
    let (db, pool, cfg) = fixture(dir.path()).await;
    let scope = cfg.for_account(1).unwrap();
    let a = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    sqlx::query("DROP TABLE avatar_history")
        .execute(&pool)
        .await
        .unwrap();
    let photo = avatar(Some(8));
    a.dialog(photo, async |_, path| {
        fs::write(path, b"partial")?;
        Err(ta_telegram::Error::Disconnected)
    })
    .await
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT avatar_photo_id FROM chats WHERE account_id=1 AND id=7"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        8
    );
    let path = dir.path().join("avatars/users/7_8.jpg");
    assert!(!path.exists());
    fs::write(&path, []).unwrap();
    a.dialog(photo, write).await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"test");
    fs::write(&path, []).unwrap();
    a.dialog(photo, async |req, tmp| {
        fs::write(&path, b"winner")?;
        write(req, tmp).await
    })
    .await
    .unwrap();
    assert_eq!(fs::read(path).unwrap(), b"winner");
    a.dialog(avatar(Some(0)), write).await.unwrap();
    assert!(dir.path().join("avatars/users/7_current.jpg").is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn preserve_dangling_link_and_refuse_redirected_subdirectory() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let (db, _, cfg) = fixture(dir.path()).await;
    let scope = cfg.for_account(1).unwrap();
    let a = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    let avatars = dir.path().join("avatars");
    fs::create_dir_all(avatars.join("users")).unwrap();
    let link = avatars.join("users/7_9.jpg");
    symlink("missing", &link).unwrap();
    a.dialog(avatar(Some(9)), unexpected).await.unwrap();
    assert!(link.is_symlink());
    symlink(dir.path(), avatars.join("chats")).unwrap();
    a.dialog(Avatar::channel(&channel(Some(8))).unwrap(), unexpected)
        .await
        .unwrap();
    assert!(!dir.path().join("-1000000000007_8.jpg").exists());
}

fn service(action: e::MessageAction) -> t::MessageService {
    t::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id: 22,
        from_id: None,
        peer_id: PeerId::channel(7).unwrap().into(),
        saved_peer_id: None,
        reply_to: None,
        date: 1,
        action,
        reactions: None,
        ttl_period: None,
    }
}

#[tokio::test]
async fn listener_refreshes_matching_entity_after_actions_and_only_fetches_new_photo() {
    let dir = tempfile::tempdir().unwrap();
    let (db, pool, mut cfg) = fixture(dir.path()).await;
    let scope = cfg.for_account(1).unwrap();
    let a = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    let edit = service(
        t::MessageActionChatEditPhoto {
            photo: t::Photo {
                id: 5,
                has_stickers: false,
                access_hash: 0,
                file_reference: vec![],
                date: 1,
                sizes: vec![],
                video_sizes: None,
                dc_id: 1,
            }
            .into(),
        }
        .into(),
    );
    let mut unrelated = channel(Some(9));
    unrelated.id = 8;
    a.refresh(
        &edit,
        async |_| Ok(vec![unrelated.clone().into(), channel(Some(6)).into()]),
        write,
    )
    .await
    .unwrap();
    a.refresh(
        &service(
            t::MessageActionChatEditTitle {
                title: "old".into(),
            }
            .into(),
        ),
        async |_| Ok(vec![channel(Some(7)).into()]),
        unexpected,
    )
    .await
    .unwrap();
    a.refresh(
        &service(e::MessageAction::ChatDeletePhoto),
        async |_| Ok(vec![channel(None).into()]),
        unexpected,
    )
    .await
    .unwrap();
    a.refresh(
        &service(e::MessageAction::Empty),
        async |_| panic!(),
        unexpected,
    )
    .await
    .unwrap();
    let row: (String, String, String, Option<i64>) = sqlx::query_as(
        "SELECT type,title,username,avatar_photo_id FROM chats WHERE id=-1000000000007",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        ("group".into(), "New title".into(), "group".into(), None)
    );
    let history: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT photo_id FROM avatar_history ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(history, [Some(6), Some(7), None]);
    let folder = dir.path().join("avatars/chats");
    assert!(folder.join("-1000000000007_6.jpg").exists());
    assert_eq!(fs::read_dir(folder).unwrap().count(), 1);
    let excluded = Config::from_map([("SKIP_TOPIC_IDS", "-1000000000007:17")]).unwrap();
    let mut reply = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
    reply.forum_topic = true;
    reply.reply_to_top_id = Some(17);
    let mut blocked = edit.clone();
    blocked.reply_to = Some(reply.into());
    Capture {
        scope: &excluded.for_account(1).unwrap(),
        ..a
    }
    .refresh(&blocked, async |_| panic!(), unexpected)
    .await
    .unwrap();
    cfg.listener.listen_chat_actions = false;
    Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &cfg.for_account(1).unwrap(),
    }
    .refresh(&edit, async |_| panic!(), unexpected)
    .await
    .unwrap();
}

#[tokio::test]
async fn basic_group_uses_signed_id_and_leaves_legacy_photo_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let (db, pool, cfg) = fixture(dir.path()).await;
    let scope = cfg.for_account(1).unwrap();
    let capture = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    let group = t::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: false,
        id: 7,
        title: "Group".into(),
        photo: t::ChatPhoto {
            has_video: true,
            photo_id: 33,
            stripped_thumb: None,
            dc_id: 2,
        }
        .into(),
        participants_count: 3,
        date: 1,
        version: 1,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    };
    let folder = dir.path().join("avatars/chats");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("-7.jpg"), b"legacy").unwrap();
    let photo = Avatar::chat(&group).unwrap();
    let (first, second) = tokio::join!(capture.dialog(photo, write), capture.dialog(photo, write));
    first.unwrap();
    second.unwrap();
    assert_eq!(fs::read(folder.join("-7.jpg")).unwrap(), b"legacy");
    assert_eq!(fs::read(folder.join("-7_33.jpg")).unwrap(), b"test");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM avatar_history WHERE chat_id=-7")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
}

/// telegram_backup.py, listener.py:2590 and db/adapter.py:2184: each failure
/// has its line, under the name of the part that met it.
#[tokio::test]
async fn failed_avatars_and_refreshes_are_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let (db, pool, cfg) = fixture(dir.path()).await;
    let scope = cfg.for_account(1).unwrap();
    let a = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    let one = |lines: Vec<String>, start: &str| {
        assert!(lines.len() == 1 && lines[0].starts_with(start), "{lines:?}");
    };
    async fn failed(_: Download, _: PathBuf) -> Rpc<FileOutcome> {
        Err(ta_telegram::Error::Disconnected)
    }
    let log = ta_say::capture();
    a.dialog(avatar(Some(8)), failed).await.unwrap();
    one(
        log.take(),
        "WARNING - telegram_archive.telegram_backup - Failed to download avatar: ",
    );
    avatar(Some(8)).save(dir.path(), 7, failed, true).await;
    one(
        log.take(),
        "WARNING - telegram_archive.listener - Failed to download avatar: ",
    );
    // telegram_backup.py:3255: no folder, so not even a try.
    let file = dir.path().join("a file");
    fs::write(&file, b"").unwrap();
    avatar(Some(8)).save(&file, 7, failed, false).await;
    one(
        log.take(),
        "ERROR - telegram_archive.telegram_backup - Error downloading profile photo: I/O error (",
    );
    avatar(Some(8)).save(&file, 7, failed, true).await;
    one(
        log.take(),
        "WARNING - telegram_archive.listener - Failed to download avatar: I/O error (",
    );
    sqlx::query("DROP TABLE avatar_history")
        .execute(&pool)
        .await
        .unwrap();
    a.dialog(avatar(Some(9)), write).await.unwrap();
    let lines = log.take();
    assert!(lines[0].ends_with("; chat update continues"), "{lines:?}");
    one(
        lines,
        "WARNING - telegram_archive.db.adapter - Could not record an avatar sighting (",
    );
    let title = t::MessageActionChatEditTitle {
        title: "secret".into(),
    };
    let refused = async |_| Err(ta_telegram::Error::Disconnected);
    a.refresh(&service(title.into()), refused, unexpected)
        .await
        .unwrap();
    one(
        log.take(),
        "WARNING - telegram_archive.listener - Failed to update chat metadata: ",
    );
}
