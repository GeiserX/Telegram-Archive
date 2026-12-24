use super::*;

#[tokio::test]
async fn only_fresh_directories_and_exclusive_reopens() {
    let root = tempfile::tempdir().unwrap();
    let legacy = root.path().join("archive.session");
    fs::write(&legacy, b"sentinel").unwrap();
    assert!(open(&legacy, true).await.is_err());
    assert!(open(&legacy, false).await.is_err());
    assert!(open(root.path(), false).await.is_err());
    let first = root.path().join("first");
    let lease = open(&first, true).await.unwrap();
    assert!(open(&first, true).await.is_err());
    assert!(open(&first, false).await.is_err());
    let second = root.path().join("second");
    let _other = tokio::spawn(async move { open(&second, true).await })
        .await
        .unwrap()
        .unwrap();
    drop(lease);
    let _reopened = open(&first, false).await.unwrap();
    assert_eq!(fs::read(legacy).unwrap(), b"sentinel");
}

#[cfg(unix)]
#[tokio::test]
async fn private_store_rejects_links_and_repairs_widened_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    open(&dir, true).await.unwrap().close().await.unwrap();
    let link = root.path().join("link");
    symlink(&dir, &link).unwrap();
    assert!(matches!(open(&link, false).await, Err(Error::Store)));
    for path in [dir.join(MARKER), dir.join(DATABASE)] {
        let other = root.path().join("other");
        fs::hard_link(&path, &other).unwrap();
        assert!(matches!(open(&dir, false).await, Err(Error::Store)));
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(matches!(open(&dir, false).await, Err(Error::Store)));
        fs::remove_file(&path).unwrap();
        fs::rename(&other, &path).unwrap();
    }
    for path in [dir.join(MARKER), dir.join(DATABASE), dir.clone()] {
        let mode = path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, if path == dir { 0o700 } else { 0o600 });
        fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o040)).unwrap();
        open(&dir, false).await.unwrap().close().await.unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, mode);
    }
    open(&dir, false).await.unwrap();
}

#[tokio::test]
async fn resume_never_creates_or_repairs_a_store() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    open(&dir, true).await.unwrap().close().await.unwrap();
    let db = dir.join(DATABASE);
    fs::remove_file(&db).unwrap();
    assert!(open(&dir, false).await.is_err());
    assert!(!db.exists());
    let mut create = OpenOptions::new();
    create.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create.mode(0o600);
    }
    create.open(&db).unwrap();
    assert!(matches!(open(&dir, false).await, Err(Error::Store)));
    assert_eq!(db.metadata().unwrap().len(), 0);
    fs::write(&db, b"sentinel").unwrap();
    assert!(matches!(open(&dir, false).await, Err(Error::Store)));
    assert_eq!(fs::read(&db).unwrap(), b"sentinel");
}

#[tokio::test]
async fn routing_and_merged_peers_survive_reopen() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    let store = open(&dir, true).await.unwrap();
    let defaults = SessionData::default();
    assert_eq!(store.home_dc_id().unwrap(), defaults.home_dc);
    let dc = DcOption {
        id: 42,
        ipv4: "127.0.0.1:1234".parse().unwrap(),
        ipv6: "[::1]:1234".parse().unwrap(),
        auth_key: Some([7; 256]),
    };
    store.set_dc_option(&dc).await.unwrap();
    store.set_home_dc_id(dc.id).await.unwrap();
    assert_eq!(store.home_dc_id().unwrap(), dc.id);
    assert!(store.dc_option(dc.id).unwrap().as_ref() == Some(&dc));
    let me = PeerInfo::User {
        id: 3,
        auth: None,
        bot: Some(false),
        is_self: Some(true),
    };
    let chat = PeerInfo::Chat { id: 3 };
    let auth = Some(PeerAuth::from_hash(-9));
    let kind = Some(ChannelKind::Community);
    store.cache_peer(me.clone()).await.unwrap();
    store
        .cache_peers(vec![
            chat.clone(),
            PeerInfo::Channel {
                id: 3,
                auth,
                kind: None,
            },
            PeerInfo::Channel {
                id: 3,
                auth: None,
                kind,
            },
        ])
        .await
        .unwrap();
    let names = [(3, "Sample".to_owned()), (-3, "Group".to_owned())];
    store.keep_names(&names).await.unwrap();
    drop(store);

    let store = open(&dir, false).await.unwrap();
    for (id, name) in names {
        assert_eq!(store.name(id).await.unwrap(), Some(name));
    }
    assert_eq!(store.home_dc_id().unwrap(), dc.id);
    assert!(store.dc_option(dc.id).unwrap().as_ref() == Some(&dc));
    assert!(store.dc_option(defaults.home_dc).unwrap().is_some());
    assert_eq!(
        store.peer(PeerId::self_user()).await.unwrap(),
        Some(me.clone())
    );
    for peer in [me, chat, PeerInfo::Channel { id: 3, auth, kind }] {
        assert_eq!(store.peer(peer.id()).await.unwrap(), Some(peer));
    }
    let other = open(&root.path().join("other"), true).await.unwrap();
    assert!(other.peer(PeerId::self_user()).await.unwrap().is_none());
    assert!(other.dc_option(dc.id).unwrap().is_none());
    assert!(other.name(3).await.unwrap().is_none());
}

#[tokio::test]
async fn checkpoints_replace_merge_and_roll_back_atomically() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    let store = open(&dir, true).await.unwrap();
    assert_eq!(
        store.updates_state().await.unwrap(),
        UpdatesState::default()
    );
    for update in [
        UpdateState::Channel { id: 1, pts: 1 },
        UpdateState::All(UpdatesState {
            channels: vec![ChannelState { id: 2, pts: 2 }],
            ..Default::default()
        }),
        UpdateState::Primary {
            pts: 10,
            date: 20,
            seq: 30,
        },
        UpdateState::Secondary { qts: 40 },
        UpdateState::Channel { id: 2, pts: 3 },
    ] {
        store.set_update_state(update).await.unwrap();
    }
    let expected = UpdatesState {
        pts: 10,
        date: 20,
        seq: 30,
        qts: 40,
        channels: vec![ChannelState { id: 2, pts: 3 }],
    };
    assert_eq!(store.updates_state().await.unwrap(), expected);
    // A duplicate channel fails after the previous rows have been deleted.
    let invalid = UpdatesState {
        channels: vec![ChannelState { id: 5, pts: 6 }; 2],
        ..Default::default()
    };
    assert!(
        store
            .set_update_state(UpdateState::All(invalid))
            .await
            .is_err()
    );
    assert_eq!(store.updates_state().await.unwrap(), expected);
    drop(store);
    let store = open(&dir, false).await.unwrap();
    assert_eq!(store.updates_state().await.unwrap(), expected);
}

#[tokio::test]
async fn reverse_lookup_tracks_refresh_and_rejects_ambiguous_dc_addresses() {
    let root = tempfile::tempdir().unwrap();
    let store = open(&root.path().join("fresh"), true).await.unwrap();
    let mut dc = DcOption {
        id: 42,
        ipv4: "192.0.2.1:443".parse().unwrap(),
        ipv6: "[2001:db8::1]:443".parse().unwrap(),
        auth_key: None,
    };
    let target = SocketAddr::V4(dc.ipv4);
    assert_eq!(store.dc_for(target), None);
    store.set_dc_option(&dc).await.unwrap();
    assert_eq!(store.dc_for(target), Some(42));
    assert_eq!(store.dc_for(SocketAddr::V6(dc.ipv6)), Some(42));
    dc.id = 43;
    store.set_dc_option(&dc).await.unwrap();
    assert_eq!(store.dc_for(target), None);
    dc.ipv4.set_port(444);
    store.set_dc_option(&dc).await.unwrap();
    assert_eq!(store.dc_for(target), Some(42));
    assert_eq!(store.dc_for(SocketAddr::V4(dc.ipv4)), Some(43));
}

#[tokio::test]
async fn a_lock_held_by_another_handle_reports_store_held() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    let lease = open(&dir, true).await.unwrap();
    let held = open(&dir, false).await.err().unwrap();
    let Error::StoreHeld(path) = &held else {
        panic!("expected StoreHeld, got {held:?}");
    };
    assert_eq!(path, &dir.join(DATABASE));
    let message = held.to_string();
    assert!(message.contains("session.sqlite"), "{message}");
    assert!(message.contains("another process"), "{message}");
    // A missing login stays distinct from a held store.
    drop(lease);
    let missing = root.path().join("missing");
    assert!(matches!(
        open(&missing, false).await,
        Err(Error::MissingStore)
    ));
    let _reopened = open(&dir, false).await.unwrap();
}

#[tokio::test]
async fn a_closed_store_folder_can_be_moved_and_deleted() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("staged");
    let store = open(&dir, true).await.unwrap();
    store.set_home_dc_id(4).await.unwrap();
    store.close().await.unwrap();
    let moved = root.path().join("published");
    fs::rename(&dir, &moved).unwrap();
    let store = open(&moved, false).await.unwrap();
    assert_eq!(store.home_dc_id().unwrap(), 4);
    store.close().await.unwrap();
    fs::remove_dir_all(&moved).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn owned_store_repairs_group_and_world_access() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    open(&dir, true).await.unwrap().close().await.unwrap();
    for (path, mode, private) in [
        (dir.clone(), 0o755, 0o700),
        (dir.join(DATABASE), 0o644, 0o600),
    ] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        open(&dir, false).await.unwrap().close().await.unwrap();
        assert_eq!(
            path.metadata().unwrap().permissions().mode() & 0o777,
            private
        );
    }
}

#[cfg(unix)]
#[test]
fn protect_covers_existing_sidecars_and_names_each_change() {
    use std::os::unix::fs::PermissionsExt;
    let names = [
        MARKER,
        DATABASE,
        "session.sqlite-wal",
        "session.sqlite-shm",
        "session.sqlite-journal",
    ];
    if let Some(path) = std::env::var_os("TA_TEST_SIDECAR_DIR") {
        let dir = Path::new(&path);
        protect(dir, dir);
        protect(dir, dir);
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    for name in names {
        let path = dir.join(name);
        fs::write(&path, []).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "store::tests::protect_covers_existing_sidecars_and_names_each_change",
            "--nocapture",
        ])
        .env("TA_TEST_SIDECAR_DIR", dir)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    let line = err
        .lines()
        .find(|s| s.contains("Tightened session store"))
        .unwrap();
    assert_eq!(err.matches("Tightened").count(), 1, "{err}");
    assert!(
        line.contains(&format!("{} from 0755 to 0700", dir.display())),
        "{err}"
    );
    for name in names {
        let path = dir.join(name);
        assert_eq!(
            path.metadata().unwrap().permissions().mode() & 0o777,
            0o600,
            "{name} still accessible"
        );
    }
    for name in names {
        let path = dir.join(name);
        assert!(
            line.contains(&format!("{} from 0644 to 0600", path.display())),
            "missing {name}: {err}"
        );
    }
}

#[cfg(unix)]
#[test]
fn protect_skips_sidecar_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("store");
    fs::create_dir(&dir).unwrap();
    let target = root.path().join("symlink-target");
    let linked = root.path().join("hard-link-target");
    for path in [&target, &linked] {
        fs::write(path, []).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    symlink(&target, dir.join("session.sqlite-wal")).unwrap();
    fs::hard_link(&linked, dir.join("session.sqlite-shm")).unwrap();
    protect(&dir, &dir);
    for path in [&target, &linked] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
    }
}

/// A logged-in store with synthetic keys, and its copy.
pub(crate) async fn logged_in(dir: &Path, key: u8, phone: &str) -> Store {
    let store = open(dir, true).await.unwrap();
    let mut dc = home(&store);
    dc.auth_key = Some([key; 256]);
    store.set_dc_option(&dc).await.unwrap();
    store
        .cache_peer(PeerInfo::User {
            id: 3,
            auth: None,
            bot: Some(false),
            is_self: Some(true),
        })
        .await
        .unwrap();
    store.keep_copy(dir, phone).await.unwrap();
    store
}

pub(crate) fn home(store: &Store) -> DcOption {
    let id = store.home_dc_id().unwrap();
    store.dc_option(id).unwrap().unwrap()
}

#[tokio::test]
async fn a_missing_or_damaged_session_comes_back_from_its_copy() {
    const PHONE: &str = "+10000000001";
    let root = tempfile::tempdir().unwrap();
    for (name, bytes) in [
        ("missing", None),
        ("empty", Some(b"".as_slice())),
        (
            "damaged",
            Some(b"not a database, but long enough to be read as one"),
        ),
    ] {
        let dir = root.path().join(name);
        logged_in(&dir, 7, PHONE).await.close().await.unwrap();
        let db = dir.join(DATABASE);
        fs::remove_file(&db).unwrap();
        if let Some(bytes) = bytes {
            fs::write(&db, bytes).unwrap();
        }
        // The journal belongs to the lost file.
        fs::write(dir.join("session.sqlite-journal"), b"old").unwrap();
        // Another account never gets this login.
        assert!(resume(&dir, "+10000000002").await.is_err(), "{name}");
        assert!(!dir.join(DAMAGED).exists());
        let store = resume(&dir, PHONE).await.unwrap();
        assert!(home(&store).auth_key == Some([7; 256]), "{name}");
        assert_eq!(fs::read(dir.join(DAMAGED)).ok().as_deref(), bytes, "{name}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&db, &dir.join(COPY)] {
                assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        store.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_copy_never_replaces_a_readable_session_or_one_in_use() {
    const PHONE: &str = "+10000000001";
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    let store = logged_in(&dir, 7, PHONE).await;
    assert!(matches!(
        resume(&dir, PHONE).await,
        Err(Error::StoreHeld(_))
    ));
    assert!(restore(&dir, PHONE).await.is_err());
    // A key saved after the copy stays.
    sqlx::query("UPDATE dc SET auth_key = ? WHERE auth_key IS NOT NULL")
        .bind([8; 256].as_slice())
        .execute(&mut *store.db.lock().await)
        .await
        .unwrap();
    store.close().await.unwrap();
    assert!(!restore(&dir, PHONE).await.unwrap());
    let store = resume(&dir, PHONE).await.unwrap();
    assert!(home(&store).auth_key == Some([8; 256]));
    store.close().await.unwrap();
    // A new login takes a new folder: the old copy cannot reach it.
    fs::remove_dir_all(&dir).unwrap();
    let store = logged_in(&dir, 9, "+10000000002").await;
    store.close().await.unwrap();
    fs::remove_file(dir.join(DATABASE)).unwrap();
    assert!(resume(&dir, PHONE).await.is_err());
    let store = resume(&dir, "+10000000002").await.unwrap();
    assert!(home(&store).auth_key == Some([9; 256]));
}

#[tokio::test]
async fn a_replaced_key_is_refused_only_for_the_login_itself() {
    let root = tempfile::tempdir().unwrap();
    // Before a login is complete, every new key is saved.
    let fresh = open(&root.path().join("fresh"), true).await.unwrap();
    let mut dc = home(&fresh);
    for key in [1, 2] {
        dc.auth_key = Some([key; 256]);
        fresh.set_dc_option(&dc).await.unwrap();
        assert!(home(&fresh).auth_key == dc.auth_key);
    }
    let dir = root.path().join("account");
    let store = logged_in(&dir, 7, "+10000000001").await;
    let good = home(&store);
    store.set_dc_option(&good).await.unwrap();
    assert!(!store.key_refused.load(Ordering::Acquire));
    for key in [1, 2] {
        dc.auth_key = Some([key; 256]);
        assert!(store.set_dc_option(&dc).await.is_err());
        assert!(store.key_refused.load(Ordering::Acquire));
        assert!(home(&store).auth_key == good.auth_key);
    }
    // Another data centre may change its key.
    dc.id = 42;
    for key in [1, 2] {
        dc.auth_key = Some([key; 256]);
        store.set_dc_option(&dc).await.unwrap();
        assert!(store.dc_option(42).unwrap().unwrap().auth_key == dc.auth_key);
    }
    store.close().await.unwrap();
    let store = open(&dir, false).await.unwrap();
    assert!(home(&store).auth_key == good.auth_key);
}

/// A kill leaves one of these states behind. Every one starts again, and
/// neither the damaged file nor the copy is lost.
#[tokio::test]
async fn a_restore_killed_at_any_step_is_finished_by_the_next_start() {
    const PHONE: &str = "+10000000001";
    let root = tempfile::tempdir().unwrap();
    for step in 0..4 {
        let dir = root.path().join(step.to_string());
        logged_in(&dir, 7, PHONE).await.close().await.unwrap();
        let name = |name: &str, step_done: bool| {
            let base = if step_done { DAMAGED } else { DATABASE };
            dir.join(format!("{base}{name}"))
        };
        fs::remove_file(dir.join(DATABASE)).unwrap();
        // 0: before the first rename. 1: the journal is aside. 2: the session
        // file is aside too. 3: a staged copy was left behind as well.
        fs::write(name("-journal", step >= 1), b"old").unwrap();
        fs::write(name("", step >= 2), b"not a database, but long enough").unwrap();
        if step == 3 {
            fs::copy(dir.join(COPY), dir.join(".tmpAbCdEf")).unwrap();
        }
        let store = resume(&dir, PHONE).await.unwrap();
        assert!(home(&store).auth_key == Some([7; 256]), "{step}");
        store.close().await.unwrap();
        assert_eq!(
            fs::read(name("", true)).unwrap(),
            b"not a database, but long enough"
        );
        // SQLite removes a journal that it cannot use when it opens the file.
        let journal = fs::read(name("-journal", true)).ok();
        assert_eq!(journal.as_deref(), (step >= 1).then_some(&b"old"[..]));
        assert!(dir.join(COPY).is_file());
        let store = resume(&dir, PHONE).await.unwrap();
        store.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_move_to_another_main_data_centre_is_saved_and_guarded_there() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    let store = logged_in(&dir, 7, "+10000000001").await;
    let old = home(&store);
    store.set_home_dc_id(42).await.unwrap();
    let mut dc = DcOption {
        id: 42,
        ..old.clone()
    };
    dc.auth_key = Some([8; 256]);
    store.set_dc_option(&dc).await.unwrap();
    assert!(home(&store).auth_key == Some([8; 256]));
    dc.auth_key = Some([9; 256]);
    assert!(store.set_dc_option(&dc).await.is_err());
    store.close().await.unwrap();
    let store = open(&dir, false).await.unwrap();
    assert_eq!(store.home_dc_id().unwrap(), 42);
    assert!(home(&store).auth_key == Some([8; 256]));
    assert!(store.dc_option(old.id).unwrap().unwrap().auth_key == old.auth_key);
}

/// `auth` starts in a new folder, so a login that Telegram ended never blocks
/// it, for the same account or another one.
#[tokio::test]
async fn a_new_login_works_beside_a_refused_one() {
    let root = tempfile::tempdir().unwrap();
    let old = logged_in(&root.path().join("old"), 7, "+10000000001").await;
    let mut dc = home(&old);
    dc.auth_key = Some([1; 256]);
    assert!(old.set_dc_option(&dc).await.is_err());
    for (name, phone) in [("same", "+10000000001"), ("other", "+10000000002")] {
        let dir = root.path().join(name);
        logged_in(&dir, 8, phone).await.close().await.unwrap();
        fs::remove_file(dir.join(DATABASE)).unwrap();
        let store = resume(&dir, phone).await.unwrap();
        assert!(home(&store).auth_key == Some([8; 256]), "{name}");
    }
}

/// SQLite cannot lock the file, as on an SMB share without `nobrl`. The error
/// names the folder, SQLite's words and the mount option.
#[tokio::test]
async fn a_store_that_sqlite_cannot_lock_names_its_path_and_the_fix() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    open(&dir, true).await.unwrap().close().await.unwrap();
    let options = SqliteConnectOptions::new().filename(dir.join(DATABASE));
    let mut other = options.connect().await.unwrap();
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut other)
        .await
        .unwrap();
    // An import opens its staged store for the permanent path.
    let wanted = root.path().join("permanent");
    let error = open_at(&dir, false, &wanted).await.err().unwrap();
    assert_eq!(
        error.to_string(),
        format!(
            "Cannot use the account store at {}: database is locked (SQLite error 5). Stop any other program that uses it. If there is none, its file system cannot lock files: mount an SMB/CIFS share with nobrl.",
            wanted.display()
        )
    );
    assert_eq!(
        error.describe(),
        "cannot use the account store: database is locked (SQLite error 5)"
    );
    other.close().await.unwrap();
    open(&dir, false).await.unwrap();
}
