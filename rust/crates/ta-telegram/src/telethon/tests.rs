use super::*;
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;

// Telethon's SQLiteSession DDL by schema version (telethon/sessions/sqlite.py,
// `_upgrade_database`): 5 added sessions.takeout_id, 7 added entities.date,
// 8 added sessions.tmp_auth_key. update_state exists from version 4.
fn ddl(version: i64) -> String {
    let mut sessions =
        "dc_id integer primary key, server_address text, port integer, auth_key blob".to_owned();
    if version >= 5 {
        sessions.push_str(", takeout_id integer");
    }
    if version >= 8 {
        sessions.push_str(", tmp_auth_key blob");
    }
    let mut entities =
        "id integer primary key, hash integer not null, username text, phone integer, name text"
            .to_owned();
    if version >= 7 {
        entities.push_str(", date integer");
    }
    let mut sql = format!(
        "CREATE TABLE version (version integer primary key);
         INSERT INTO version VALUES ({version});
         CREATE TABLE sessions ({sessions});
         CREATE TABLE entities ({entities});"
    );
    if version >= 4 {
        sql.push_str(
            "CREATE TABLE update_state (id integer primary key, pts integer, qts integer, date integer, seq integer);",
        );
    }
    sql
}

fn random_key() -> [u8; 256] {
    let mut key = [0; 256];
    getrandom::fill(&mut key).unwrap();
    key
}

fn key_id(key: &[u8]) -> u64 {
    u64::from_le_bytes(Sha1::digest(key)[12..20].try_into().unwrap())
}

async fn connect(path: &Path) -> SqliteConnection {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap()
}

struct Fixture<'a> {
    version: i64,
    dc: i32,
    address: &'a str,
    port: i64,
    key: &'a [u8],
}

async fn telethon(path: &Path, f: Fixture<'_>) -> SqliteConnection {
    let mut db = connect(path).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl(f.version)))
        .execute(&mut db)
        .await
        .unwrap();
    let extra = match f.version {
        ..=4 => "",
        5..=7 => ", NULL",
        _ => ", NULL, x''",
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO sessions VALUES (?, ?, ?, ?{extra})"
    )))
    .bind(f.dc)
    .bind(f.address)
    .bind(f.port)
    .bind(f.key)
    .execute(&mut db)
    .await
    .unwrap();
    db
}

async fn native(dir: &Path) -> (i32, BTreeMap<i32, DcOption>, UpdatesState, store::Store) {
    let store = store::open(dir, false).await.unwrap();
    let home = store.home_dc_id().unwrap();
    let mut dcs = BTreeMap::new();
    for id in 1..=5 {
        if let Some(dc) = store.dc_option(id).unwrap() {
            dcs.insert(id, dc);
        }
    }
    let state = store.updates_state().await.unwrap();
    (home, dcs, state, store)
}

fn listing(dir: &Path) -> Vec<(OsString, Vec<u8>, std::time::SystemTime)> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file() && !fs81_is_lock(p))
        .map(|p| {
            let modified = p.metadata().unwrap().modified().unwrap();
            (
                p.file_name().unwrap().to_owned(),
                fs::read(&p).unwrap(),
                modified,
            )
        })
        .collect();
    entries.sort();
    entries
}

#[tokio::test]
async fn every_schema_version_and_data_center_keeps_the_key_and_route() {
    let root = tempfile::tempdir().unwrap();
    let mut case = 0;
    for version in 1..=8 {
        for (dc, address, port) in [
            (1, "149.154.175.53", 443),
            (2, "149.154.167.51", 443),
            (3, "149.154.175.100", 443),
            (4, "149.154.167.91", 443),
            (5, "91.108.56.130", 443),
            (2, "2001:67c:4e8:f002::a", 443),
            (2, "149.154.167.40", 80),
        ] {
            case += 1;
            let key = random_key();
            let source = root.path().join(format!("case{case}.session"));
            telethon(
                &source,
                Fixture {
                    version,
                    dc,
                    address,
                    port,
                    key: &key,
                },
            )
            .await
            .close()
            .await
            .unwrap();
            let before = fs::read(&source).unwrap();
            let dir = root.path().join(format!("case{case}"));
            let imported = import(&source, &dir).await.unwrap();
            assert_eq!(imported.dc_id, dc);
            assert_eq!(imported.auth_key_id, key_id(&key));
            assert!(!imported.update_state);
            let (home, dcs, state, _store) = native(&dir).await;
            assert_eq!(home, dc);
            let option = &dcs[&dc];
            assert_eq!(option.auth_key, Some(key));
            assert_eq!(
                grammers_crypto::AuthKey::from_bytes(option.auth_key.unwrap()).key_id(),
                key_id(&key).to_le_bytes()
            );
            match address.parse::<IpAddr>().unwrap() {
                IpAddr::V4(ip) => assert_eq!(option.ipv4, SocketAddrV4::new(ip, port as u16)),
                IpAddr::V6(ip) => {
                    assert_eq!(option.ipv6, SocketAddrV6::new(ip, port as u16, 0, 0));
                    // IPv4 keeps grammers' known route to the same DC.
                    assert_eq!(option.ipv4.port(), 443);
                    assert!(!option.ipv4.ip().is_unspecified());
                }
            }
            // Only the home DC carries a key. Test servers stay among test servers.
            assert_eq!(dcs.values().filter(|d| d.auth_key.is_some()).count(), 1);
            let test = address == "149.154.167.40";
            assert_eq!(dcs.len(), 5);
            if test {
                assert_eq!(dcs[&1].ipv4, TEST_DCS[0].1);
                assert_eq!(dcs[&3].ipv4, TEST_DCS[2].1);
            } else {
                assert_eq!(dcs[&1].ipv4.ip(), &Ipv4Addr::new(149, 154, 175, 53));
            }
            assert_eq!(state.pts, 0, "no update state means a fresh baseline");
            assert_eq!(fs::read(&source).unwrap(), before);
        }
    }
}

#[tokio::test]
async fn cached_whitelist_peers_survive_without_channel_checkpoints() {
    for head in [
        "INSERT INTO update_state VALUES (0, 1, 0, 0, 0)",
        "INSERT INTO update_state VALUES (0, 0, 0, 0, 0)",
        "DROP TABLE update_state",
    ] {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("acct.session");
        let key = random_key();
        let mut db = telethon(
            &source,
            Fixture {
                version: 8,
                dc: 2,
                address: "149.154.167.51",
                port: 443,
                key: &key,
            },
        )
        .await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(head))
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO entities (id, hash) VALUES
             (123456789, -111), (-1001234567890, 222), (-100555, 333),
             (456, 0), (789, 'invalid'), (-321, 0), (0, 444);",
        )
        .execute(&mut db)
        .await
        .unwrap();
        db.close().await.unwrap();
        let dir = root.path().join("acct");
        import(&source, &dir).await.unwrap();
        let (_, _, state, store) = native(&dir).await;
        assert!(state.channels.is_empty());
        for (id, hash) in [
            (PeerId::user(123456789), -111),
            (PeerId::channel(1234567890), 222),
            (PeerId::channel(555), 333),
        ] {
            let peer = store.peer_ref(id.unwrap()).await.unwrap();
            assert_eq!(
                peer.map(|p| p.auth.hash()),
                Some(hash),
                "cached whitelist hash missing"
            );
        }
        assert!(
            store
                .peer_ref(PeerId::chat(321).unwrap())
                .await
                .unwrap()
                .is_some()
        );
        for id in [456, 789] {
            assert!(
                store
                    .peer(PeerId::user(id).unwrap())
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[tokio::test]
async fn long_legacy_channel_marks_keep_the_modern_hash_when_both_exist() {
    let mut db = connect(Path::new(":memory:")).await;
    sqlx::raw_sql(
        "CREATE TABLE entities (id INTEGER PRIMARY KEY, hash INTEGER);
         INSERT INTO entities VALUES (-10012345678901, 111),
                                     (-10012345678902, 222),
                                     (-1012345678902, 333);",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let peers: HashMap<_, _> = entities(&mut db)
        .await
        .into_iter()
        .map(|p| (p.id(), p.auth().unwrap().hash()))
        .collect();
    assert_eq!(
        peers.get(&PeerId::channel(12345678901).unwrap()),
        Some(&111),
        "long legacy mark missing"
    );
    assert_eq!(
        peers.get(&PeerId::channel(12345678902).unwrap()),
        Some(&333)
    );
}

#[tokio::test]
async fn update_state_and_channel_hashes_carry_over() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("acct.session");
    let key = random_key();
    let mut db = telethon(
        &source,
        Fixture {
            version: 8,
            dc: 4,
            address: "149.154.167.91",
            port: 443,
            key: &key,
        },
    )
    .await;
    // Python's datetime.timestamp() stores a REAL date for the account row.
    sqlx::raw_sql(
        "INSERT INTO update_state VALUES (0, 1234, 56, 1700000000.75, 78);
         INSERT INTO update_state VALUES (777, 90, 0, 1700000001, 0);
         INSERT INTO update_state VALUES (888, 91, 0, 1700000001, 0);
         INSERT INTO update_state VALUES (999, 0, 0, 1700000001, 0);
         INSERT INTO entities VALUES (0, 4242, NULL, NULL, NULL, 1);
         INSERT INTO entities VALUES (-1000000000777, 5555, 'chan', NULL, 'Channel', 1);
         INSERT INTO entities VALUES (-1000000000999, 6666, NULL, NULL, NULL, 1);
         INSERT INTO update_state VALUES (555, 12, 0, 1700000001, 0);
         INSERT INTO entities VALUES (-100555, 4444, NULL, NULL, NULL, 1);",
    )
    .execute(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    let dir = root.path().join("acct");
    let imported = import(&source, &dir).await.unwrap();
    assert!(imported.update_state);
    let (home, _, state, store) = native(&dir).await;
    assert_eq!(home, 4);
    assert_eq!(
        (state.pts, state.qts, state.date, state.seq),
        (1234, 56, 1_700_000_000, 78)
    );
    // 555 was marked the pre-1.24 way, as the text "-100555". 888 has no
    // cached hash but keeps its checkpoint, so the dialog walk cannot seed a
    // newer head over it. 999 has no pts.
    assert_eq!(
        state.channels,
        vec![
            ChannelState { id: 555, pts: 12 },
            ChannelState { id: 777, pts: 90 },
            ChannelState { id: 888, pts: 91 }
        ]
    );
    let peer = store.peer(PeerId::channel(777).unwrap()).await.unwrap();
    assert!(matches!(
        peer,
        Some(PeerInfo::Channel { id: 777, auth: Some(auth), kind: None }) if auth.hash() == 5555
    ));
    assert!(
        store
            .peer(PeerId::channel(888).unwrap())
            .await
            .unwrap()
            .is_none()
    );
    // The resume path journals nothing and keeps the imported head.
    assert!(store.pending().await.unwrap().is_none());
}

#[tokio::test]
async fn an_account_head_of_zero_takes_a_fresh_baseline() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("acct.session");
    let key = random_key();
    let mut db = telethon(
        &source,
        Fixture {
            version: 4,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &key,
        },
    )
    .await;
    sqlx::raw_sql("INSERT INTO update_state VALUES (777, 90, 0, 0, 0)")
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    let dir = root.path().join("acct");
    assert!(!import(&source, &dir).await.unwrap().update_state);
    let (_, _, state, _store) = native(&dir).await;
    assert_eq!(state, UpdatesState::default());
}

#[tokio::test]
async fn refuses_hot_journal() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("archive");
    let [live, backup, _] = telethon_files(&dir);
    fs81_session(&live, &random_key()).await;
    fs::copy(&live, backup).unwrap();
    let journal = root.path().join("archive.session-journal");
    fs::write(&journal, b"pending rollback").unwrap();

    let err = import_if_missing(&dir).await.map(|_| ()).unwrap_err();
    let message = err.to_string();
    assert!(!message.starts_with("invalid"), "{message}");
    assert!(message.contains("-journal"), "{message}");
    assert!(message.contains("start and stop 9.x once"), "{message}");
    assert!(!dir.exists());
    assert_eq!(fs::read(&journal).unwrap(), b"pending rollback");

    // An empty journal is safe, but its disappearance during import is a change.
    fs::write(&journal, []).unwrap();
    let staged = stage_if_missing(&dir, std::future::pending())
        .await
        .unwrap()
        .unwrap();
    fs::remove_file(&journal).unwrap();
    assert!(matches!(
        staged.publish(),
        Err(Error::SessionInUse(CHANGED))
    ));
    assert!(!dir.exists());

    fs::write(&journal, []).unwrap();
    assert!(import_if_missing(&dir).await.unwrap().is_some());
}

#[tokio::test]
async fn a_key_still_in_the_write_ahead_log_stops_the_import_until_the_writer_closes() {
    let root = tempfile::tempdir().unwrap();
    let sessions = root.path().join("session");
    fs::create_dir(&sessions).unwrap();
    let source = sessions.join("telegram_backup.session");
    let key = random_key();
    let mut db = connect(&source).await;
    sqlx::raw_sql("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl(8)))
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions VALUES (2, '149.154.167.51', 443, ?, NULL, x'')")
        .bind(&key[..])
        .execute(&mut db)
        .await
        .unwrap();
    // Keep the writer open, as a live 9.x container would: the key exists
    // only in telegram_backup.session-wal.
    let before = listing(&sessions);
    assert!(
        before
            .iter()
            .any(|(n, ..)| n == "telegram_backup.session-wal")
    );
    let dir = sessions.join("telegram_backup");
    // The log means the writer still has the file open: nothing is copied.
    let error = import_if_missing(&dir).await.unwrap_err();
    assert!(!error.to_string().starts_with("invalid"), "{error}");
    assert!(matches!(error, Error::SessionInUse(WAL_PRESENT)));
    assert!(!dir.exists());
    assert_eq!(listing(&sessions), before);
    // The writer closes: SQLite folds the log into the file and removes it.
    db.close().await.unwrap();
    let before = listing(&sessions);
    assert!(before.iter().all(|(n, ..)| n == "telegram_backup.session"));
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert_eq!(native(&dir).await.1[&2].auth_key, Some(key));
    // Same files, same bytes, same times. Only the new store directory appeared.
    assert_eq!(listing(&sessions), before);
    let names: Vec<_> = fs::read_dir(&sessions)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| {
            !n.to_string_lossy().starts_with("telegram_backup.session")
                && !fs81_is_lock(Path::new(n))
        })
        .collect();
    assert_eq!(names, ["telegram_backup"]);
}

#[tokio::test]
async fn first_start_falls_back_like_9x_and_runs_once() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("telegram_backup");
    // Nothing to import: no store and no error, so resume reports login.
    assert_eq!(import_if_missing(&dir).await.unwrap(), None);
    assert!(!dir.exists());
    let [live, golden, snapshot] = telethon_files(&dir);
    // The live file lost its key; the golden copy from the last verified
    // connect still has one. The older snapshot must not win.
    let key = random_key();
    let stale = random_key();
    for (path, key) in [
        (&live, &[][..]),
        (&golden, &key[..]),
        (&snapshot, &stale[..]),
    ] {
        telethon(
            path,
            Fixture {
                version: 7,
                dc: 1,
                address: "149.154.175.53",
                port: 443,
                key,
            },
        )
        .await
        .close()
        .await
        .unwrap();
    }
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    // Idempotent: a later start, or a manual import, never replaces the store.
    let marker = fs::read(dir.join("session.sqlite")).unwrap();
    assert_eq!(import_if_missing(&dir).await.unwrap(), None);
    assert!(matches!(
        import(&snapshot, &dir).await,
        Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read(dir.join("session.sqlite")).unwrap(), marker);
    assert_eq!(native(&dir).await.1[&1].auth_key, Some(key));
    // No staging directory is left behind.
    let leftovers = fs::read_dir(root.path())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ta-")
        })
        .count();
    assert_eq!(leftovers, 0);
}

#[tokio::test]
async fn an_empty_or_damaged_live_file_falls_back_to_the_9x_backups() {
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    for (name, live) in [
        ("empty", &b""[..]),
        ("damaged", &b"SQLite format 3\0trunc"[..]),
    ] {
        let dir = root.path().join(name);
        let [main, golden, _] = telethon_files(&dir);
        fs::write(&main, live).unwrap();
        telethon(
            &golden,
            Fixture {
                version: 8,
                dc: 4,
                address: "149.154.167.91",
                port: 443,
                key: &key,
            },
        )
        .await
        .close()
        .await
        .unwrap();
        let imported = import_if_missing(&dir).await.unwrap().unwrap();
        assert_eq!(imported.auth_key_id, key_id(&key));
        assert_eq!(fs::read(&main).unwrap(), live);
    }
    // With no usable backup the damage is reported, and nothing is created.
    let dir = root.path().join("only-damaged");
    let [main, ..] = telethon_files(&dir);
    fs::write(&main, b"").unwrap();
    assert!(matches!(
        import_if_missing(&dir).await,
        Err(Error::InvalidSession(_))
    ));
    assert!(!dir.exists());
    // Only logged-out files: resume reports that a login is needed.
    let dir = root.path().join("logged-out");
    let [main, ..] = telethon_files(&dir);
    telethon(
        &main,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &[],
        },
    )
    .await
    .close()
    .await
    .unwrap();
    assert!(matches!(
        import_if_missing(&dir).await,
        Err(Error::Unauthorized)
    ));
    assert!(!dir.exists());
    let error = crate::Account::resume(&dir, crate::Options::new(1), "15550100")
        .await
        .err();
    assert!(matches!(error, Some(Error::Unauthorized)), "{error:?}");
    assert!(!dir.exists());
}

thread_local! {
    /// Runs on the live file right after each copy, as a writer would.
    pub(super) static DURING_COPY: std::cell::RefCell<Option<fn(&Path)>> =
        const { std::cell::RefCell::new(None) };
}

#[tokio::test]
async fn a_file_still_being_written_stops_the_import_instead_of_using_a_backup() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("busy");
    let [main, golden, _] = telethon_files(&dir);
    let key = random_key();
    for path in [&main, &golden] {
        telethon(
            path,
            Fixture {
                version: 8,
                dc: 2,
                address: "149.154.167.51",
                port: 443,
                key: &key,
            },
        )
        .await
        .close()
        .await
        .unwrap();
    }
    // A running 9.x writes the live file during every copy attempt.
    fn append(path: &Path) {
        use std::io::Write;
        if path.extension().is_some_and(|e| e == "session") {
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(&[0]).unwrap();
        }
    }
    DURING_COPY.with(|hook| *hook.borrow_mut() = Some(append));
    let result = import_if_missing(&dir).await;
    DURING_COPY.with(|hook| *hook.borrow_mut() = None);
    assert!(
        matches!(result, Err(Error::SessionInUse(CHANGED))),
        "{result:?}"
    );
    assert!(!dir.exists());
}

#[cfg(unix)]
#[test]
fn staging_and_copied_keys_are_private_whatever_the_umask_and_source_mode() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let holder = staging(root.path()).unwrap();
    assert_eq!(
        holder.path().metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    let source = root.path().join("open.session");
    fs::write(&source, b"key material").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
    let copy = holder.path().join("copy");
    private_copy(&source, &copy).unwrap();
    assert_eq!(copy.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&copy).unwrap(), b"key material");
}

#[cfg(unix)]
#[tokio::test]
async fn the_imported_store_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("acct");
    let [source, ..] = telethon_files(&dir);
    let key = random_key();
    telethon(
        &source,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &key,
        },
    )
    .await
    .close()
    .await
    .unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();
    import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    for entry in fs::read_dir(&dir).unwrap() {
        let mode = entry.unwrap().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }
    assert_eq!(
        source.metadata().unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn a_session_name_ending_in_session_keeps_its_store_beside_the_file() {
    for (configured, store) in [
        ("/data/session/work.session", "/data/session/work"),
        ("/data/session/work", "/data/session/work"),
        (
            "/data/session/telegram_backup",
            "/data/session/telegram_backup",
        ),
        ("/data/session/.session", "/data/session/.session.store"),
        ("/data/session/..session", "/data/session/..session.store"),
        ("/data/session/...session", "/data/session/...session.store"),
        ("work.session", "work"),
        ("x.session", "x"),
        ("/data/session/a.session.bak", "/data/session/a.session.bak"),
    ] {
        assert_eq!(store_dir(Path::new(configured)), Path::new(store));
    }
    // 9.x appends its backup suffixes to the configured name as it is.
    for (configured, files) in [
        (
            "/d/work",
            [
                "/d/work.session",
                "/d/work.session.authenticated",
                "/d/work.session.bak",
            ],
        ),
        (
            "/d/work.session",
            [
                "/d/work.session",
                "/d/work.session.session.authenticated",
                "/d/work.session.session.bak",
            ],
        ),
        (
            "/d/.session",
            [
                "/d/.session",
                "/d/.session.session.authenticated",
                "/d/.session.session.bak",
            ],
        ),
    ] {
        assert_eq!(
            telethon_files(Path::new(configured)),
            files.map(PathBuf::from)
        );
    }
}

#[tokio::test]
async fn a_session_name_ending_in_session_falls_back_to_the_backups_9x_wrote() {
    let root = tempfile::tempdir().unwrap();
    let configured = root.path().join("work.session");
    let [live, golden, _] = telethon_files(&configured);
    fs::write(&live, b"").unwrap();
    let key = random_key();
    telethon(
        &golden,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &key,
        },
    )
    .await
    .close()
    .await
    .unwrap();
    let imported = import_if_missing(&configured).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert!(root.path().join("work").is_dir());
    assert_eq!(fs::read(&live).unwrap(), b"");
}

#[tokio::test]
async fn a_dot_only_session_name_imports_beside_its_file() {
    let root = tempfile::tempdir().unwrap();
    let configured = root.path().join(".session");
    let key = random_key();
    telethon(
        &configured,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &key,
        },
    )
    .await
    .close()
    .await
    .unwrap();
    let before = fs::read(&configured).unwrap();
    let imported = import_if_missing(&configured).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert!(root.path().join(".session.store").is_dir());
    assert_eq!(fs::read(&configured).unwrap(), before);
}

#[test]
fn a_test_session_on_ipv6_keeps_only_test_routes() {
    let address: Ipv6Addr = "2001:67c:4e8:f002::e".parse().unwrap();
    let options = dc_options(&Telethon {
        dc_id: 2,
        address: IpAddr::V6(address),
        port: 443,
        auth_key: Zeroizing::new([7; 256]),
        state: None,
        peers: vec![],
    });
    assert_eq!(options.len(), 3);
    assert_eq!(options[&2].ipv6, SocketAddrV6::new(address, 443, 0, 0));
    assert_eq!(options[&2].ipv4, v4(149, 154, 167, 40));
    assert_eq!(options[&1].ipv4, v4(149, 154, 175, 10));
    assert!(options[&2].auth_key.is_some() && options[&1].auth_key.is_none());
}

#[cfg(unix)]
#[test]
fn a_lock_on_a_marker_moved_away_guards_nothing() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("marker");
    fs::write(&marker, b"").unwrap();
    // Opened before a discard and a new import replaced the path.
    let held = fs::File::open(&marker).unwrap();
    store::still_at(&held, &marker).unwrap();
    fs::rename(&marker, root.path().join("moved")).unwrap();
    fs::write(&marker, b"").unwrap();
    assert!(matches!(store::still_at(&held, &marker), Err(Error::Store)));
    store::still_at(&fs::File::open(&marker).unwrap(), &marker).unwrap();
}

#[test]
fn publishing_never_replaces_a_directory_created_meanwhile() {
    let root = tempfile::tempdir().unwrap();
    let (staged, store) = (root.path().join("staged"), root.path().join("store"));
    fs::create_dir(&staged).unwrap();
    fs::create_dir(&store).unwrap();
    assert!(matches!(
        publish(&staged, &store, root.path()),
        Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert!(staged.is_dir() && store.is_dir());
    fs::remove_dir(&store).unwrap();
    publish(&staged, &store, root.path()).unwrap();
    assert!(!staged.exists() && store.is_dir());
}

#[tokio::test]
async fn resume_with_a_session_name_ending_in_session_imports_beside_the_file() {
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (port, _) = mock::start(key, mock::Reply::Authorized { phone: "15550100" }).await;
    // SESSION_NAME=work.session: Telethon wrote exactly the configured path.
    let configured = root.path().join("work.session");
    telethon(
        &configured,
        Fixture {
            version: 8,
            dc: 2,
            address: "127.0.0.1",
            port: port.into(),
            key: &key,
        },
    )
    .await
    .close()
    .await
    .unwrap();
    let before = fs::read(&configured).unwrap();
    let account = crate::Account::resume(&configured, crate::Options::new(1), "15550100")
        .await
        .expect("the store lives beside the Telethon file, not on top of it");
    account.shutdown().await.unwrap();
    assert_eq!(
        native(&root.path().join("work")).await.1[&2].auth_key,
        Some(key)
    );
    assert_eq!(fs::read(&configured).unwrap(), before);
}

#[tokio::test]
async fn several_accounts_import_their_own_sessions() {
    let root = tempfile::tempdir().unwrap();
    let mut keys = Vec::new();
    for (name, dc) in [
        ("telegram_backup", 2),
        ("telegram_backup_account2", 4),
        ("custom", 5),
    ] {
        let key = random_key();
        let [source, ..] = telethon_files(&root.path().join(name));
        telethon(
            &source,
            Fixture {
                version: 8,
                dc,
                address: "149.154.167.51",
                port: 443,
                key: &key,
            },
        )
        .await
        .close()
        .await
        .unwrap();
        keys.push((name, dc, key));
    }
    for (name, dc, key) in keys {
        let dir = root.path().join(name);
        let imported = import_if_missing(&dir).await.unwrap().unwrap();
        assert_eq!((imported.dc_id, imported.auth_key_id), (dc, key_id(&key)));
        assert_eq!(native(&dir).await.1[&dc].auth_key, Some(key));
    }
}

#[tokio::test]
async fn unusable_files_are_refused_without_leaving_a_store() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("acct");
    let source = root.path().join("source.session");
    // Not SQLite at all.
    fs::write(&source, b"not a database").unwrap();
    assert!(matches!(
        import(&source, &dir).await,
        Err(Error::InvalidSession(_))
    ));
    fs::remove_file(&source).unwrap();
    // A key of the wrong length.
    telethon(
        &source,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &[7; 255],
        },
    )
    .await
    .close()
    .await
    .unwrap();
    assert!(matches!(
        import(&source, &dir).await,
        Err(Error::InvalidSession(_))
    ));
    fs::remove_file(&source).unwrap();
    // Two keyed rows leave the account ambiguous.
    let mut db = telethon(
        &source,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &random_key(),
        },
    )
    .await;
    sqlx::query("INSERT INTO sessions VALUES (4, '149.154.167.91', 443, ?, NULL, x'')")
        .bind(&random_key()[..])
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    assert!(matches!(
        import(&source, &dir).await,
        Err(Error::InvalidSession(_))
    ));
    fs::remove_file(&source).unwrap();
    // A bad address or port.
    for (address, port) in [
        ("not-an-ip", 443),
        ("149.154.167.51", 0),
        ("149.154.167.51", 70000),
    ] {
        telethon(
            &source,
            Fixture {
                version: 6,
                dc: 2,
                address,
                port,
                key: &random_key(),
            },
        )
        .await
        .close()
        .await
        .unwrap();
        assert!(matches!(
            import(&source, &dir).await,
            Err(Error::InvalidSession(_))
        ));
        fs::remove_file(&source).unwrap();
    }
    // Logged out: Telethon writes an empty key.
    telethon(
        &source,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &[],
        },
    )
    .await
    .close()
    .await
    .unwrap();
    assert!(matches!(
        import(&source, &dir).await,
        Err(Error::Unauthorized)
    ));
    // No partial store, no staging leftovers.
    assert!(!dir.exists());
    let names: Vec<_> = fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| !fs81_is_lock(Path::new(n)))
        .collect();
    assert_eq!(names, ["source.session"]);
}

/// Sessions written by a real Telethon: run
/// `python rust/crates/ta-telegram/tests/telethon_fixtures.py fixtures DIR`
/// and set `TA_TELETHON_FIXTURES=DIR`. Skipped when unset.
#[tokio::test]
async fn sessions_written_by_telethon_round_trip() {
    let Some(fixtures) = std::env::var_os("TA_TELETHON_FIXTURES") else {
        eprintln!("TA_TELETHON_FIXTURES unset; skipping the Telethon round trip");
        return;
    };
    let fixtures = PathBuf::from(fixtures);
    let out = tempfile::tempdir().unwrap();
    let mut checked = 0;
    for entry in fs::read_dir(&fixtures).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let expect = flat_json(&fs::read_to_string(&path).unwrap());
        let source = path.with_extension("session");
        let before = fs::read(&source).unwrap();
        let dir = out.path().join(path.file_stem().unwrap());
        let imported = import(&source, &dir).await.unwrap();
        assert_eq!(
            i64::from(imported.dc_id),
            expect["dc_id"],
            "{}",
            path.display()
        );
        assert_eq!(
            imported.auth_key_id as i64,
            expect["auth_key_id"],
            "{}",
            path.display()
        );
        let (home, dcs, state, _store) = native(&dir).await;
        assert_eq!(i64::from(home), expect["dc_id"]);
        assert_eq!(
            grammers_crypto::AuthKey::from_bytes(dcs[&home].auth_key.unwrap()).key_id(),
            (expect["auth_key_id"] as u64).to_le_bytes()
        );
        assert_eq!(i64::from(state.pts), expect["pts"]);
        assert_eq!(
            state.channels.len() as i64,
            expect["channels"],
            "{}",
            path.display()
        );
        assert_eq!(fs::read(&source).unwrap(), before);
        checked += 1;
    }
    assert!(checked > 0, "no fixtures in {}", fixtures.display());
    // CI greps stdout for this line.
    println!("checked {checked} Telethon sessions");
}

// The fixtures are flat objects of integers; avoid a JSON dependency.
fn flat_json(text: &str) -> BTreeMap<String, i64> {
    text.trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .split(',')
        .filter(|pair| !pair.trim().is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once(':').unwrap();
            (
                k.trim().trim_matches('"').to_owned(),
                v.trim().parse().unwrap(),
            )
        })
        .collect()
}

use crate::tl;

/// A loopback data center that knows only the imported key. It decrypts each
/// MTProto 2.0 packet with that key and answers the calls a resume makes, so
/// the test proves the client reuses the key instead of logging in again.
mod mock {
    use super::*;
    use crate::tl::{Identifiable, Serializable};
    use grammers_mtproto::{
        DequeBuffer,
        transport::{self, Full, Transport},
    };
    use sha2::Sha256;
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    const RPC_RESULT: u32 = 0xf35c6d01;
    const CONTAINER: u32 = 0x73f1f8dc;
    const MSGS_ACK: u32 = 0x62d6b459;
    const INVOKE_WITH_LAYER: u32 = 0xda9b0d0d;

    #[derive(Default)]
    pub(super) struct Seen {
        /// TCP connections accepted, counted before any byte is read.
        pub connections: usize,
        pub key_ids: Vec<u64>,
        /// Unencrypted packets: a client would send these to create a new key.
        pub plain: usize,
        pub requests: Vec<u32>,
    }

    #[derive(Clone)]
    pub(super) enum Reply {
        Authorized {
            phone: &'static str,
        },
        /// The key is known but its login was ended (Settings > Devices).
        Revoked,
        /// As `Authorized`, but the first identity check is held: the mock
        /// signals `held`, then answers only once `release` is notified.
        HoldFirst {
            phone: &'static str,
            first: Arc<std::sync::atomic::AtomicBool>,
            held: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        },
    }

    /// A `HoldFirst` reply, with its `held` and `release` signals.
    pub(super) fn hold_first(
        phone: &'static str,
    ) -> (Reply, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let held = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let reply = Reply::HoldFirst {
            phone,
            first: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            held: held.clone(),
            release: release.clone(),
        };
        (reply, held, release)
    }

    pub(super) async fn start(key: [u8; 256], reply: Reply) -> (u16, Arc<Mutex<Seen>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let shared = seen.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                shared.lock().unwrap().connections += 1;
                tokio::spawn(serve(socket, key, reply.clone(), shared.clone()));
            }
        });
        (port, seen)
    }

    fn sha256(parts: &[&[u8]]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for part in parts {
            hasher.update(part);
        }
        hasher.finalize().into()
    }

    // https://core.telegram.org/mtproto/description, x = 0 from the client.
    fn aes(key: &[u8; 256], msg_key: &[u8], x: usize) -> ([u8; 32], [u8; 32]) {
        let a = sha256(&[msg_key, &key[x..x + 36]]);
        let b = sha256(&[&key[40 + x..76 + x], msg_key]);
        let mut k = [0; 32];
        let mut iv = [0; 32];
        k[..8].copy_from_slice(&a[..8]);
        k[8..24].copy_from_slice(&b[8..24]);
        k[24..].copy_from_slice(&a[24..]);
        iv[..8].copy_from_slice(&b[..8]);
        iv[8..24].copy_from_slice(&a[8..24]);
        iv[24..].copy_from_slice(&b[24..]);
        (k, iv)
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn i64_at(b: &[u8], at: usize) -> i64 {
        i64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    fn config() -> Vec<u8> {
        tl::enums::Config::Config(tl::types::Config {
            default_p2p_contacts: false,
            preload_featured_stickers: false,
            revoke_pm_inbox: false,
            blocked_mode: false,
            force_try_ipv6: false,
            date: 1_700_000_000,
            expires: 1_900_000_000,
            test_mode: true,
            this_dc: 2,
            dc_options: Vec::new(),
            dc_txt_domain_name: String::new(),
            chat_size_max: 200,
            megagroup_size_max: 200_000,
            forwarded_count_max: 100,
            online_update_period_ms: 210_000,
            offline_blur_timeout_ms: 5_000,
            offline_idle_timeout_ms: 30_000,
            online_cloud_timeout_ms: 300_000,
            notify_cloud_delay_ms: 30_000,
            notify_default_delay_ms: 1_500,
            push_chat_period_ms: 60_000,
            push_chat_limit: 2,
            edit_time_limit: 172_800,
            revoke_time_limit: i32::MAX,
            revoke_pm_time_limit: i32::MAX,
            rating_e_decay: 2_419_200,
            stickers_recent_limit: 200,
            channels_read_media_period: 604_800,
            tmp_sessions: None,
            call_receive_timeout_ms: 20_000,
            call_ring_timeout_ms: 90_000,
            call_connect_timeout_ms: 30_000,
            call_packet_timeout_ms: 10_000,
            me_url_prefix: String::new(),
            autoupdate_url_prefix: None,
            gif_search_username: None,
            venue_search_username: None,
            img_search_username: None,
            static_maps_provider: None,
            caption_length_max: 1024,
            message_length_max: 4096,
            webfile_dc_id: 4,
            suggested_lang_code: None,
            lang_pack_version: None,
            base_lang_pack_version: None,
            reactions_default: None,
            autologin_token: None,
        })
        .to_bytes()
    }

    fn me(phone: &str) -> Vec<u8> {
        let user = tl::types::User {
            is_self: true,
            contact: false,
            mutual_contact: false,
            deleted: false,
            bot: false,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min: false,
            bot_inline_geo: false,
            support: false,
            scam: false,
            apply_min_photo: false,
            fake: false,
            bot_attach_menu: false,
            premium: false,
            attach_menu_enabled: false,
            bot_can_edit: false,
            close_friend: false,
            stories_hidden: false,
            stories_unavailable: false,
            contact_require_premium: false,
            bot_business: false,
            bot_has_main_app: false,
            bot_forum_view: false,
            bot_forum_can_manage_topics: false,
            bot_can_manage_bots: false,
            bot_guestchat: false,
            bot_guard: false,
            bot_forum_sidebar: false,
            id: 4242,
            access_hash: Some(1),
            first_name: Some("Synthetic".into()),
            last_name: None,
            username: None,
            phone: Some(phone.into()),
            photo: None,
            status: None,
            bot_info_version: None,
            restriction_reason: None,
            bot_inline_placeholder: None,
            lang_code: None,
            emoji_status: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            bot_active_users: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_community_id: None,
        };
        vec![tl::enums::User::from(user)].to_bytes()
    }

    fn rpc_error(code: i32, message: &str) -> Vec<u8> {
        tl::enums::RpcError::from(tl::types::RpcError {
            error_code: code,
            error_message: message.into(),
        })
        .to_bytes()
    }

    async fn serve(mut socket: TcpStream, key: [u8; 256], reply: Reply, seen: Arc<Mutex<Seen>>) {
        let key_id = grammers_crypto::AuthKey::from_bytes(key).key_id();
        let mut framing = Full::new();
        let mut input = Vec::new();
        let mut sent = 0i64;
        loop {
            let mut chunk = [0; 16 * 1024];
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => input.extend_from_slice(&chunk[..n]),
            }
            loop {
                let offset = match framing.unpack(&mut input) {
                    Ok(offset) => offset,
                    Err(transport::Error::MissingBytes) => break,
                    Err(_) => return,
                };
                let packet = input[offset.data_range.clone()].to_vec();
                input.drain(..offset.next_offset);
                let id = u64::from_le_bytes(packet[..8].try_into().unwrap());
                seen.lock().unwrap().key_ids.push(id);
                if id == 0 {
                    seen.lock().unwrap().plain += 1;
                    return;
                }
                if packet[..8] != key_id {
                    return;
                }
                let msg_key = &packet[8..24];
                let (k, iv) = aes(&key, msg_key, 0);
                let mut plain = packet[24..].to_vec();
                grammers_crypto::aes::ige_decrypt(&mut plain, &k, &iv);
                assert_eq!(&sha256(&[&key[88..120], &plain])[8..24], msg_key);
                let header = plain[..16].to_vec();
                let len = u32_at(&plain, 28) as usize;
                let body = &plain[32..32 + len];
                let mut messages = Vec::new();
                if u32_at(body, 0) == CONTAINER {
                    let mut at = 8;
                    for _ in 0..u32_at(body, 4) {
                        let size = u32_at(body, at + 12) as usize;
                        messages.push((i64_at(body, at), body[at + 16..at + 16 + size].to_vec()));
                        at += 16 + size;
                    }
                } else {
                    messages.push((i64_at(&plain, 16), body.to_vec()));
                }
                for (msg_id, body) in messages {
                    let ctor = u32_at(&body, 0);
                    let result = match ctor {
                        MSGS_ACK => continue,
                        INVOKE_WITH_LAYER => config(),
                        _ => {
                            seen.lock().unwrap().requests.push(ctor);
                            match (&reply, ctor) {
                                (Reply::Revoked, _) => rpc_error(401, "AUTH_KEY_UNREGISTERED"),
                                (
                                    Reply::Authorized { phone },
                                    tl::functions::users::GetUsers::CONSTRUCTOR_ID,
                                ) => me(phone),
                                (
                                    Reply::HoldFirst {
                                        phone,
                                        first,
                                        held,
                                        release,
                                    },
                                    tl::functions::users::GetUsers::CONSTRUCTOR_ID,
                                ) => {
                                    if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                                        held.notify_one();
                                        release.notified().await;
                                    }
                                    me(phone)
                                }
                                (_, tl::functions::updates::GetState::CONSTRUCTOR_ID) => {
                                    tl::enums::updates::State::State(tl::types::updates::State {
                                        pts: 77,
                                        qts: 1,
                                        date: 1_700_000_000,
                                        seq: 1,
                                        unread_count: 0,
                                    })
                                    .to_bytes()
                                }
                                _ => rpc_error(400, "MOCK_UNSUPPORTED"),
                            }
                        }
                    };
                    sent += 1;
                    let mut out = header.clone();
                    let server_id = (1_700_000_000i64 << 32) | (sent << 2) | 1;
                    out.extend_from_slice(&server_id.to_le_bytes());
                    out.extend_from_slice(&((sent as i32) * 2 + 1).to_le_bytes());
                    let content = [
                        &RPC_RESULT.to_le_bytes()[..],
                        &msg_id.to_le_bytes(),
                        &result,
                    ]
                    .concat();
                    out.extend_from_slice(&(content.len() as i32).to_le_bytes());
                    out.extend_from_slice(&content);
                    let mut padding = 16 - out.len() % 16;
                    if padding < 12 {
                        padding += 16;
                    }
                    out.extend(std::iter::repeat_n(0u8, padding));
                    let msg_key: [u8; 16] =
                        sha256(&[&key[96..128], &out])[8..24].try_into().unwrap();
                    let (k, iv) = aes(&key, &msg_key, 8);
                    grammers_crypto::aes::ige_encrypt(&mut out, &k, &iv);
                    let mut frame = DequeBuffer::with_capacity(out.len() + 24, 16);
                    frame.extend_back(&key_id);
                    frame.extend_back(&msg_key);
                    frame.extend_back(&out);
                    framing.pack(&mut frame);
                    if socket.write_all(&frame[..]).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

async fn mock_session(
    root: &Path,
    name: &str,
    port: u16,
    key: &[u8; 256],
    pts: Option<i32>,
) -> PathBuf {
    let dir = root.join(name);
    let [source, ..] = telethon_files(&dir);
    let mut db = telethon(
        &source,
        Fixture {
            version: 8,
            dc: 2,
            address: "127.0.0.1",
            port: port.into(),
            key,
        },
    )
    .await;
    if let Some(pts) = pts {
        sqlx::query("INSERT INTO update_state VALUES (0, ?, 3, 1700000000, 4)")
            .bind(pts)
            .execute(&mut db)
            .await
            .unwrap();
    }
    db.close().await.unwrap();
    dir
}

#[tokio::test]
async fn an_imported_session_resumes_against_a_data_center_that_knows_only_its_key() {
    use tl::Identifiable;
    let get_users = tl::functions::users::GetUsers::CONSTRUCTOR_ID;
    let get_state = tl::functions::updates::GetState::CONSTRUCTOR_ID;
    let root = tempfile::tempdir().unwrap();
    for saved in [None, Some(50)] {
        let key = random_key();
        let (port, seen) = mock::start(key, mock::Reply::Authorized { phone: "15550100" }).await;
        let dir = mock_session(root.path(), &format!("acct{port}"), port, &key, saved).await;
        let [source, ..] = telethon_files(&dir);
        let before = fs::read(&source).unwrap();
        let account = crate::Account::resume(&dir, crate::Options::new(1), "+1 555 0100")
            .await
            .expect("an imported session resumes without a login");
        let tl::enums::User::User(me) = account.me() else {
            panic!("no account")
        };
        assert_eq!(me.phone.as_deref(), Some("15550100"));
        account.shutdown().await.unwrap();
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.plain, 0, "no new key exchange");
            assert!(!seen.key_ids.is_empty());
            assert!(seen.key_ids.iter().all(|id| *id == key_id(&key)));
            assert!(seen.requests.contains(&get_users));
            // A carried-over head resumes catch-up; none takes a fresh baseline.
            assert_eq!(seen.requests.contains(&get_state), saved.is_none());
        }
        let (home, dcs, state, _store) = native(&dir).await;
        assert_eq!(home, 2);
        assert_eq!(dcs[&2].auth_key, Some(key));
        assert_eq!(state.pts, saved.unwrap_or(77));
        assert_eq!(fs::read(&source).unwrap(), before);
    }

    // The configured phone still decides, as for any resume.
    let key = random_key();
    let (port, _) = mock::start(key, mock::Reply::Authorized { phone: "15550100" }).await;
    let dir = mock_session(root.path(), "other", port, &key, None).await;
    let [source, ..] = telethon_files(&dir);
    let before = fs::read(&source).unwrap();
    assert!(matches!(
        crate::Account::resume(&dir, crate::Options::new(1), "15550199").await,
        Err(Error::WrongAccount)
    ));
    // The import of the wrong login is undone, so a corrected phone or
    // Telethon file is imported on the next start.
    assert!(!dir.exists());
    assert_eq!(fs::read(&source).unwrap(), before);
    crate::Account::resume(&dir, crate::Options::new(1), "15550100")
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
    // A store that was already there is never removed.
    assert!(matches!(
        crate::Account::resume(&dir, crate::Options::new(1), "15550199").await,
        Err(Error::WrongAccount)
    ));
    assert!(dir.is_dir());

    // A login ended elsewhere fails closed, without a new key or a code.
    let key = random_key();
    let (port, seen) = mock::start(key, mock::Reply::Revoked).await;
    let dir = mock_session(root.path(), "revoked", port, &key, None).await;
    assert!(matches!(
        crate::Account::resume(&dir, crate::Options::new(1), "15550100").await,
        Err(Error::Unauthorized)
    ));
    assert_eq!(seen.lock().unwrap().plain, 0);
}

// ---- firststart81: first start against a WAL-only 9.x writer, a wrong
// phone with a failed discard, and a second start inside the discard ----
// Synthetic data only: random keys, the loopback mock data center above, and
// placeholder phones from the 555-01xx fiction range.

type Fs81Entry = (PathBuf, Option<Vec<u8>>, std::time::SystemTime);

/// Every entry under `root`, recursively: (relative path, bytes or None for a
/// directory, mtime). Detects any created, removed or modified file.
/// The session lock file and the v10 queue lock beside it: an import creates
/// them and never deletes them, as 9.x does its lock. The lock tests check
/// them on their own.
fn fs81_is_lock(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n == LOCK_FILE || n == IMPORT_LOCK_FILE)
}

fn fs81_tree(root: &Path) -> Vec<Fs81Entry> {
    fs81_tree_unread(root, &[])
}

/// Like [fs81_tree], but never opens the named files. A live writer holds
/// byte-range locks on its `-wal` and `-shm`, and Windows refuses to read
/// locked bytes.
fn fs81_tree_unread(root: &Path, unread: &[&str]) -> Vec<Fs81Entry> {
    fn walk(base: &Path, dir: &Path, unread: &[&str], out: &mut Vec<Fs81Entry>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if fs81_is_lock(&path) {
                continue;
            }
            let meta = path.symlink_metadata().unwrap();
            let rel = path.strip_prefix(base).unwrap().to_owned();
            if unread.iter().any(|f| rel == Path::new(f)) {
                continue;
            }
            if meta.is_dir() {
                out.push((rel, None, meta.modified().unwrap()));
                walk(base, &path, unread, out);
            } else {
                out.push((
                    rel,
                    Some(fs::read(&path).unwrap()),
                    meta.modified().unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, unread, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The tree without the entries under `skip` (component-wise, so the store
/// `acct` is dropped but the Telethon file `acct.session` is kept) and
/// without the named files. The walk never enters a skipped folder: an open
/// store holds an exclusive lock on its marker file, and Windows refuses to
/// read locked bytes.
fn fs81_tree_without(root: &Path, skip: &[&str], files: &[&str]) -> Vec<Fs81Entry> {
    fs81_tree_unread(root, &[skip, files].concat())
}

/// Staging leftovers, found by name only. A live writer holds byte-range
/// locks on its `-wal` and `-shm`, and Windows refuses to read locked bytes.
fn fs81_leftovers(root: &Path) -> Vec<PathBuf> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if fs81_is_lock(&path) {
                continue;
            }
            let rel = path.strip_prefix(base).unwrap().to_owned();
            if path.symlink_metadata().unwrap().is_dir() {
                walk(base, &path, out);
            }
            out.push(rel);
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out.retain(|p| {
        p.components().any(|c| {
            c.as_os_str()
                .to_string_lossy()
                .starts_with(".ta-telethon-import-")
        })
    });
    out
}

/// Files a first start must never touch: a 9.x snapshot, an unrelated file
/// and another account's directory, all beside the session.
fn fs81_sentinels(parent: &Path, dir: &Path) {
    let [_, _, bak] = telethon_files(dir);
    fs::write(&bak, b"FS81-SENTINEL bak backup").unwrap();
    fs::write(parent.join("unrelated.txt"), b"FS81-SENTINEL unrelated").unwrap();
    fs::create_dir(parent.join("other-account")).unwrap();
    fs::write(
        parent.join("other-account").join("data"),
        b"FS81-SENTINEL other",
    )
    .unwrap();
}

/// A valid, importable 9.x backup with another key: an import that fell back
/// to it would publish a store with the wrong key.
async fn fs81_other_backup(dir: &Path, port: u16) {
    let [_, golden, _] = telethon_files(dir);
    telethon(
        &golden,
        Fixture {
            version: 8,
            dc: 2,
            address: "127.0.0.1",
            port: port.into(),
            key: &random_key(),
        },
    )
    .await
    .close()
    .await
    .unwrap();
}

/// No TCP connection reached the mock, not just no complete packet. The
/// pause lets the mock accept a connection already on its way.
async fn fs81_assert_no_network(seen: &std::sync::Mutex<mock::Seen>) {
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.connections, 0, "a connection was opened");
    assert!(seen.key_ids.is_empty(), "{:?}", seen.key_ids);
    assert_eq!(seen.plain, 0);
    assert!(seen.requests.is_empty(), "{:x?}", seen.requests);
}

// A running 9.x in WAL mode, as 9.x sets it: one open SQLite connection on its
// own thread, with automatic checkpoints off so every commit lands in `-wal`
// and the main file keeps its bytes and mtime.
static FS81_WRITER: std::sync::Mutex<
    Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
> = std::sync::Mutex::new(None);
thread_local! {
    /// Commits made by the DURING_COPY hook on this test's thread.
    static FS81_COMMITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Hook for DURING_COPY: the writer commits one transaction while the import
/// is between copying the main file and copying its log.
fn fs81_commit_to_wal(path: &Path) {
    if path.extension().is_some_and(|e| e == "session") {
        let writer = FS81_WRITER.lock().unwrap();
        let (go, done) = writer.as_ref().expect("writer running");
        go.send(()).unwrap();
        done.recv().unwrap();
        FS81_COMMITS.with(|n| n.set(n.get() + 1));
    }
}

/// Start the writer on `live` and wait until it holds the key in WAL mode.
/// Dropping the channel in FS81_WRITER stops it: the connection closes,
/// SQLite checkpoints and removes the log, as when 9.x stops.
fn fs81_start_writer(live: PathBuf, port: u16, key: [u8; 256]) -> std::thread::JoinHandle<()> {
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut db = connect(&live).await;
            sqlx::raw_sql("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
                .execute(&mut db)
                .await
                .unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(ddl(8)))
                .execute(&mut db)
                .await
                .unwrap();
            sqlx::query("INSERT INTO sessions VALUES (2, '127.0.0.1', ?, ?, NULL, x'')")
                .bind(i64::from(port))
                .bind(&key[..])
                .execute(&mut db)
                .await
                .unwrap();
            sqlx::query("INSERT INTO update_state VALUES (0, 40, 3, 1700000000, 4)")
                .execute(&mut db)
                .await
                .unwrap();
            done_tx.send(()).unwrap();
            // Each commit is what 9.x does when it saves its update state.
            while go_rx.recv().is_ok() {
                sqlx::query("UPDATE update_state SET pts = pts + 1 WHERE id = 0")
                    .execute(&mut db)
                    .await
                    .unwrap();
                done_tx.send(()).unwrap();
            }
            db.close().await.unwrap();
        });
    });
    done_rx.recv().unwrap();
    *FS81_WRITER.lock().unwrap() = Some((go_tx, done_rx));
    thread
}

#[tokio::test]
async fn firststart81_a_writer_that_changes_only_the_wal_stops_the_first_start() {
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (port, seen) = mock::start(key, mock::Reply::Authorized { phone: "15550100" }).await;
    let dir = root.path().join("wal81");
    let [live, ..] = telethon_files(&dir);
    let wal = PathBuf::from(format!("{}-wal", live.display()));
    fs81_sentinels(root.path(), &dir);
    fs81_other_backup(&dir, port).await;
    let writer = fs81_start_writer(live.clone(), port, key);
    // The key and the account head are only in the log so far.
    assert!(wal.is_file());
    let (main_bytes, main_mtime) = (
        fs::read(&live).unwrap(),
        fs::metadata(&live).unwrap().modified().unwrap(),
    );
    let wal_len = fs::metadata(&wal).unwrap().len();
    // Only the writer's -wal and -shm may change; everything else is fixed.
    let volatile = ["wal81.session-wal", "wal81.session-shm"];
    let before = fs81_tree_without(root.path(), &[], &volatile);

    FS81_COMMITS.with(|n| n.set(0));
    DURING_COPY.with(|hook| *hook.borrow_mut() = Some(fs81_commit_to_wal));
    let result = crate::Account::resume(&dir, crate::Options::new(1), "15550100").await;
    DURING_COPY.with(|hook| *hook.borrow_mut() = None);

    assert!(
        matches!(result, Err(Error::SessionInUse(WAL_PRESENT))),
        "{:?}",
        result.err()
    );
    // The writer's log was there, so no copy was attempted: the hook never
    // ran, and the log and the main file kept their bytes and mtime.
    assert_eq!(FS81_COMMITS.with(|n| n.get()), 0);
    assert_eq!(fs::metadata(&wal).unwrap().len(), wal_len);
    assert_eq!(fs::read(&live).unwrap(), main_bytes);
    assert_eq!(fs::metadata(&live).unwrap().modified().unwrap(), main_mtime);
    // No store, not even from the valid backup, and no staging leftovers.
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree_without(root.path(), &[], &volatile), before);
    // The refusal came before any connection: no capture can have started.
    fs81_assert_no_network(&seen).await;

    // The writer stops: its connection closes and SQLite folds the log into
    // the main file. The next start imports the newest head and resumes.
    drop(FS81_WRITER.lock().unwrap().take());
    writer.join().unwrap();
    assert!(!wal.exists());
    let stopped = fs81_tree(root.path());
    let account = crate::Account::resume(&dir, crate::Options::new(1), "15550100")
        .await
        .expect("the first start after the writer stopped imports and resumes");
    account.shutdown().await.unwrap();
    let (home, dcs, state, _store) = native(&dir).await;
    assert_eq!(home, 2);
    assert_eq!(
        dcs[&2].auth_key,
        Some(key),
        "the live key, not the backup's"
    );
    assert_eq!(state.pts, 40, "the head the writer committed");
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(
        fs81_tree_without(root.path(), &["wal81"], &[]),
        stopped,
        "the import only added the store"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.plain, 0, "no new key exchange");
    assert!(seen.key_ids.iter().all(|id| *id == key_id(&key)));
}

#[tokio::test]
async fn firststart81_a_wrong_phone_discards_only_the_staged_store_and_retries() {
    use tl::Identifiable;
    let get_users = tl::functions::users::GetUsers::CONSTRUCTOR_ID;
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (port, seen) = mock::start(key, mock::Reply::Authorized { phone: "15550100" }).await;
    let dir = mock_session(root.path(), "acct81", port, &key, Some(60)).await;
    fs81_sentinels(root.path(), &dir);
    fs81_other_backup(&dir, port).await;
    let before = fs81_tree(root.path());

    // Twice: a repeated wrong phone behaves the same and never accumulates.
    for attempt in 0..2 {
        let result = crate::Account::resume(&dir, crate::Options::new(1), "15550199").await;
        assert!(
            matches!(result, Err(Error::WrongAccount)),
            "attempt {attempt}: {:?}",
            result.err()
        );
        assert!(!dir.exists(), "attempt {attempt}");
        assert!(fs81_leftovers(root.path()).is_empty(), "attempt {attempt}");
        assert_eq!(fs81_tree(root.path()), before, "attempt {attempt}");
    }
    // The identity check is the only RPC the mock saw: no state, difference,
    // dialog or history RPC. (The start still opened its capture guard in the
    // store before the check; the discard removed it with the store.)
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.plain, 0);
        assert!(seen.key_ids.iter().all(|id| *id == key_id(&key)));
        assert_eq!(
            seen.requests,
            [get_users, get_users],
            "{:x?}",
            seen.requests
        );
    }

    let account = crate::Account::resume(&dir, crate::Options::new(1), "+1 555 0100")
        .await
        .expect("the right phone imports and resumes");
    account.shutdown().await.unwrap();
    let (_, dcs, state, _store) = native(&dir).await;
    assert_eq!(dcs[&2].auth_key, Some(key));
    assert_eq!(state.pts, 60, "the carried-over head survives the discards");
    assert_eq!(fs81_tree_without(root.path(), &["acct81"], &[]), before);
    assert!(fs81_leftovers(root.path()).is_empty());
}

/// A loopback relay to the mock that, when armed, takes write permission
/// away from `parent` as the first connection arrives. By then the import
/// has staged its store, so only the cleanup after the check needs the room.
#[cfg(unix)]
async fn fs81_relay(
    target: u16,
    parent: PathBuf,
    armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> u16 {
    use std::os::unix::fs::PermissionsExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
            }
            let mut outbound = tokio::net::TcpStream::connect(("127.0.0.1", target))
                .await
                .unwrap();
            tokio::spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    });
    port
}

/// Private staging directories an import left beside its store.
#[cfg(unix)]
fn fs81_staging_left(parent: &Path) -> Vec<PathBuf> {
    fs::read_dir(parent)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".ta-telethon-import-"))
        })
        .collect()
}

/// A wrong phone is never published, even when the folder turns read-only
/// during the check and the staged store cannot be deleted. Nothing reaches
/// the store's path, and a later start imports again.
#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_wrong_phone_in_a_read_only_folder_publishes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    use tl::Identifiable;
    let get_users = tl::functions::users::GetUsers::CONSTRUCTOR_ID;
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("sessions");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
    let root_user = fs::create_dir(parent.join("probe")).is_ok();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    if root_user {
        // Root ignores the mode, so this failure cannot be staged here. The
        // marker makes the skip visible; the evidence scripts fail on it.
        println!("FS81-SKIP read-only folder: running as root");
        return;
    }
    let key = random_key();
    let (mock_port, seen) = mock::start(key, mock::Reply::Authorized { phone: "15550100" }).await;
    let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let port = fs81_relay(mock_port, parent.clone(), armed.clone()).await;
    let dir = mock_session(&parent, "keep81", port, &key, None).await;
    fs81_sentinels(&parent, &dir);
    let before = fs81_tree(&parent);

    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = crate::Account::resume(&dir, crate::Options::new(1), "15550199").await;
    let locked = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(locked, 0o500, "the relay staged the failure");
    assert!(
        matches!(result, Err(Error::WrongAccount)),
        "{:?}",
        result.err()
    );
    // The wrong login never reached the store's path.
    assert!(!dir.exists(), "a wrong account was published");
    assert_eq!(seen.lock().unwrap().requests, [get_users]);
    // At most the private staging directory the read-only folder kept, with
    // the originals unchanged. Remove it as an operator would.
    for left in fs81_staging_left(&parent) {
        assert_eq!(
            fs::metadata(&left).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir_all(left).unwrap();
    }
    assert!(fs81_leftovers(&parent).is_empty());
    assert_eq!(fs81_tree(&parent), before);
    // The next start imports again, and the right phone resumes.
    crate::Account::resume(&dir, crate::Options::new(1), "15550100")
        .await
        .expect("the right phone imports and resumes")
        .shutdown()
        .await
        .unwrap();
    assert_eq!(native(&dir).await.1[&2].auth_key, Some(key));
    assert_eq!(seen.lock().unwrap().plain, 0);
}

/// A second start with the right phone, begun while a first start with the
/// wrong phone is still checking its staged import, keeps its own store: the
/// first start publishes nothing and removes nothing at the store's path.
#[tokio::test]
async fn firststart81_a_second_start_during_a_wrong_check_keeps_its_own_store() {
    use tl::Identifiable;
    let get_users = tl::functions::users::GetUsers::CONSTRUCTOR_ID;
    let get_state = tl::functions::updates::GetState::CONSTRUCTOR_ID;
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (reply, held, release) = mock::hold_first("15550100");
    let (port, seen) = mock::start(key, reply).await;
    let dir = mock_session(root.path(), "race81", port, &key, None).await;
    fs81_sentinels(root.path(), &dir);
    let before = fs81_tree(root.path());

    let waiting = std::sync::Arc::new(tokio::sync::Notify::new());
    super::LOCK_WAIT.with(|wait| *wait.borrow_mut() = Some(waiting.clone()));
    let first = {
        let dir = dir.clone();
        tokio::spawn(async move {
            crate::Account::resume(&dir, crate::Options::new(1), "15550199")
                .await
                .err()
        })
    };
    tokio::time::timeout(crate::HANG_GUARD, held.notified())
        .await
        .expect("the first start never reached its identity check");
    // The first start's check is in flight on its staged store.
    assert!(!dir.exists());
    let second = {
        let dir = dir.clone();
        tokio::spawn(async move {
            let account = crate::Account::resume(&dir, crate::Options::new(1), "15550100").await?;
            account.shutdown().await?;
            fs::write(dir.join(FS81_SECOND_MARK), b"second").map_err(Error::from)
        })
    };
    tokio::time::timeout(crate::HANG_GUARD, waiting.notified())
        .await
        .expect("the second start never waited for the import lock");
    assert!(!second.is_finished());
    release.notify_one();
    let first = tokio::time::timeout(crate::HANG_GUARD, first)
        .await
        .expect("the first start hung");
    assert!(matches!(first.unwrap(), Some(Error::WrongAccount)));
    tokio::time::timeout(crate::HANG_GUARD, second)
        .await
        .expect("the second start hung")
        .unwrap()
        .expect("the second start resumes");
    // The second start's store is at its path, whole, with the key.
    assert!(dir.join(FS81_SECOND_MARK).is_file());
    let (_, dcs, _, _store) = native(&dir).await;
    assert_eq!(dcs[&2].auth_key, Some(key));
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree_without(root.path(), &["race81"], &[]), before);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.plain, 0);
    // The first check, then the second start's trial check and the fresh
    // baseline it publishes with the store, then its normal start's check.
    assert_eq!(seen.requests, [get_users, get_users, get_state, get_users]);
}

/// A file only the second start's store has.
const FS81_SECOND_MARK: &str = "fs81-second-start";

/// A stop during the identity check of a first-start import ends the start
/// with every client shut down and publishes nothing, so the next start
/// imports again instead of resuming an unverified store.
#[tokio::test]
async fn a_stop_during_the_import_check_publishes_nothing_and_the_next_start_imports() {
    use tl::Identifiable;
    let get_users = tl::functions::users::GetUsers::CONSTRUCTOR_ID;
    let get_state = tl::functions::updates::GetState::CONSTRUCTOR_ID;
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (reply, held, _release) = mock::hold_first("15550100");
    let (port, seen) = mock::start(key, reply).await;
    let dir = mock_session(root.path(), "stop81", port, &key, None).await;
    let before = fs81_tree(root.path());

    let stopped = tokio::time::timeout(
        crate::HANG_GUARD,
        crate::Account::resume_until(&dir, crate::Options::new(1), "15550100", held.notified()),
    )
    .await
    .expect("a stop during the identity check did not end the start");
    assert!(
        matches!(stopped, Err(Error::Cancelled)),
        "{:?}",
        stopped.err()
    );
    assert!(!dir.exists(), "a stopped start published its import");
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree(root.path()), before);
    // The next start does not skip the import: the store is built again,
    // checked and published.
    crate::Account::resume(&dir, crate::Options::new(1), "15550100")
        .await
        .expect("the next start imports and resumes")
        .shutdown()
        .await
        .unwrap();
    assert_eq!(native(&dir).await.1[&2].auth_key, Some(key));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.plain, 0);
    // The stopped check, then the next start's trial check and fresh
    // baseline, then its normal start's check.
    assert_eq!(seen.requests, [get_users, get_users, get_state, get_users]);
}

/// First starts of sessions in different folders do not wait for each other:
/// the second account finishes while the first one's identity check is held.
#[tokio::test]
async fn an_import_in_another_folder_does_not_wait_for_a_held_check() {
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (reply, held, release) = mock::hold_first("15550100");
    let (port, _seen) = mock::start(key, reply).await;
    for folder in ["a", "b"] {
        fs::create_dir(root.path().join(folder)).unwrap();
    }
    let a = mock_session(&root.path().join("a"), "one", port, &key, None).await;
    let b = mock_session(&root.path().join("b"), "two", port, &key, None).await;
    let first = tokio::spawn(async move {
        let account = crate::Account::resume(&a, crate::Options::new(1), "15550100").await?;
        account.shutdown().await
    });
    held.notified().await;
    let second = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let account = crate::Account::resume(&b, crate::Options::new(1), "15550100").await?;
        account.shutdown().await
    })
    .await;
    release.notify_one();
    let second = second.expect("the second account waited for the first one's check");
    second.expect("the second account resumes");
    first.await.unwrap().expect("the first account resumes");
}

/// A start that waits for another import of the same session ends on stop
/// instead of waiting for that import's identity check.
#[tokio::test]
async fn a_start_waiting_for_the_same_import_ends_on_stop() {
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (reply, held, release) = mock::hold_first("15550100");
    let (port, _seen) = mock::start(key, reply).await;
    let dir = mock_session(root.path(), "wait81", port, &key, None).await;
    let first = {
        let dir = dir.clone();
        tokio::spawn(async move {
            let account = crate::Account::resume(&dir, crate::Options::new(1), "15550100").await?;
            account.shutdown().await
        })
    };
    held.notified().await;
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::Account::resume_until(
            &dir,
            crate::Options::new(1),
            "15550100",
            std::future::ready(()),
        ),
    )
    .await;
    release.notify_one();
    let second = second.expect("a stopped start kept waiting for the import lock");
    assert!(
        matches!(second, Err(Error::Cancelled)),
        "{:?}",
        second.err()
    );
    first.await.unwrap().expect("the first start resumes");
}

thread_local! {
    /// The stop of a start, set by the AFTER_TRIAL hook.
    static LATE_STOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A stop that arrives once the import's identity check has passed, while
/// its trial client shuts down, publishes nothing.
#[tokio::test]
async fn a_stop_after_the_import_check_publishes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let key = random_key();
    let (port, _seen) = mock::start(key, mock::Reply::Authorized { phone: "15550100" }).await;
    let dir = mock_session(root.path(), "late81", port, &key, None).await;
    let before = fs81_tree(root.path());
    crate::account::AFTER_TRIAL.with(|hook| hook.set(Some(|| LATE_STOP.with(|s| s.set(true)))));
    let stop = std::future::poll_fn(|_| {
        if LATE_STOP.with(std::cell::Cell::get) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    });
    let result = crate::Account::resume_until(&dir, crate::Options::new(1), "15550100", stop)
        .await
        .err();
    crate::account::AFTER_TRIAL.with(|hook| hook.set(None));
    assert!(
        LATE_STOP.with(std::cell::Cell::get),
        "the trial never shut down"
    );
    assert!(matches!(result, Some(Error::Cancelled)), "{result:?}");
    assert!(
        !dir.exists(),
        "a start stopped after its check published the import"
    );
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree(root.path()), before);
}

/// A live file this process cannot read stops the start with that error. It
/// is not damage, so the 9.x backups are not tried.
#[cfg(unix)]
#[tokio::test]
async fn firststart81_an_unreadable_live_file_fails_closed_without_the_backups() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("closed81");
    let [live, ..] = telethon_files(&dir);
    fs81_other_backup(&dir, 443).await;
    telethon(
        &live,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &random_key(),
        },
    )
    .await
    .close()
    .await
    .unwrap();
    fs::set_permissions(&live, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&live).is_ok() {
        fs::set_permissions(&live, fs::Permissions::from_mode(0o600)).unwrap();
        println!("FS81-SKIP unreadable file: running as root");
        return;
    }
    let result = import_if_missing(&dir).await;
    fs::set_permissions(&live, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        matches!(&result, Err(Error::File(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{result:?}"
    );
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());
}

// ---- firststart81 r3/r4: a Telethon file that 9.x still has open ----
// The holder is a real `python3` process with its own SQLite, as 9.x is. It
// replays what 9.x does with its session (`telegram_archive/connection.py`):
// WAL mode, a TRUNCATE checkpoint after authorising, `shutil.copy2` of the
// open file to its backup, then more work on the same connection.

thread_local! {
    /// Runs on the source right before the store is published.
    pub(super) static BEFORE_PUBLISH: std::cell::RefCell<Option<fn(&Path)>> =
        const { std::cell::RefCell::new(None) };
    /// Runs on the live path right before each candidate file is tried.
    pub(super) static BEFORE_CANDIDATE: std::cell::RefCell<Option<fn(&Path)>> =
        const { std::cell::RefCell::new(None) };
}

/// A hook and the name of the change it makes.
#[cfg(unix)]
type Fs81Hook = (fn(&Path), &'static str);

#[cfg(unix)]
thread_local! {
    /// Copies of a live `.session` file made on this test's thread.
    static FS81_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// A 9.x that opens the session while the import builds its store.
    static FS81_LATE: std::cell::RefCell<Option<Fs81Holder>> =
        const { std::cell::RefCell::new(None) };
    /// The live file a late 9.x restores and opens, for hooks that see only
    /// the source, a backup.
    static FS81_LIVE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(unix)]
fn fs81_wal(live: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", live.display()))
}

#[cfg(unix)]
fn fs81_shm(live: &Path) -> PathBuf {
    PathBuf::from(format!("{}-shm", live.display()))
}

/// A `python3` process holding the live file like 9.x, driven over stdin.
/// Killed and reaped on drop. The test fails, never skips, without `python3`.
#[cfg(unix)]
struct Fs81Holder {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

#[cfg(unix)]
impl Fs81Holder {
    // argv: live, golden, key (hex), ddl, "new" or "open", journal mode.
    const SCRIPT: &'static str = "import shutil, sqlite3, sys\n\
        live, golden, key, ddl, how, journal = sys.argv[1:7]\n\
        db = sqlite3.connect(live, isolation_level=None)\n\
        mode = db.execute('PRAGMA journal_mode=' + journal).fetchone()[0]\n\
        assert mode == journal, mode\n\
        db.execute('PRAGMA busy_timeout=30000')\n\
        if how == 'new':\n\
        \x20   db.executescript(ddl)\n\
        \x20   db.execute(\"INSERT INTO sessions VALUES (2, '149.154.167.51', 443, ?, NULL, x'')\", (bytes.fromhex(key),))\n\
        \x20   db.execute('INSERT INTO update_state VALUES (0, 40, 3, 1700000000, 4)')\n\
        \x20   db.execute('PRAGMA wal_checkpoint(TRUNCATE)')\n\
        \x20   print('truncated', flush=True)\n\
        \x20   sys.stdin.readline()\n\
        \x20   shutil.copy2(live, golden)\n\
        \x20   db.execute('SELECT count(*) FROM sessions').fetchall()\n\
        db.execute('UPDATE update_state SET pts = pts + 1 WHERE id = 0')\n\
        print('ready', flush=True)\n\
        sys.stdin.readline()\n\
        db.close()\n";

    /// Start the holder and wait for its first line, `first`.
    fn spawn(
        live: &Path,
        golden: &Path,
        key: &[u8; 256],
        how: &str,
        journal: &str,
        first: &str,
    ) -> Self {
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let mut child = std::process::Command::new("python3")
            .arg("-c")
            .arg(Self::SCRIPT)
            .arg(live)
            .arg(golden)
            .arg(&hex)
            .arg(ddl(8))
            .arg(how)
            .arg(journal)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("python3 is required: this test must not pass without its holder");
        let stdin = child.stdin.take();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut holder = Self {
            child,
            stdin,
            stdout,
        };
        holder.expect(first);
        holder
    }

    /// 9.x from a new login to idle: the key is written, the log emptied by
    /// the checkpoint, the open file copied to its backup, one more commit.
    fn nine_x(live: &Path, golden: &Path, key: &[u8; 256]) -> Self {
        let mut holder = Self::spawn(live, golden, key, "new", "wal", "truncated");
        holder.next();
        holder.expect("ready");
        holder
    }

    fn expect(&mut self, want: &str) {
        use std::io::BufRead;
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), want, "python3 holder");
    }

    fn next(&mut self) {
        use std::io::Write;
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin).unwrap();
        stdin.flush().unwrap();
    }

    /// 9.x stops: the connection closes cleanly and the process exits.
    fn stop(&mut self) {
        drop(self.stdin.take());
        assert!(self.child.wait().unwrap().success());
    }

    /// 9.x dies with the file open (SIGKILL, out of memory, power loss).
    fn kill(&mut self) {
        self.child.kill().unwrap();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
impl Drop for Fs81Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Hook for DURING_COPY: counts the copies of the live file.
#[cfg(unix)]
fn fs81_count_copy(path: &Path) {
    if path.extension().is_some_and(|e| e == "session") {
        FS81_COPIES.with(|n| n.set(n.get() + 1));
    }
}

/// Run the first-start import with the copy counter, and return the result
/// and how many copies of the live file it made.
#[cfg(unix)]
async fn fs81_counted_import(dir: &Path) -> (Result<Option<Imported>>, usize) {
    FS81_COPIES.with(|n| n.set(0));
    DURING_COPY.with(|hook| *hook.borrow_mut() = Some(fs81_count_copy));
    let result = import_if_missing(dir).await;
    DURING_COPY.with(|hook| *hook.borrow_mut() = None);
    (result, FS81_COPIES.with(|n| n.get()))
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_an_idle_9x_stops_the_first_start_before_any_copy_until_it_stops() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("idle81");
    let [live, golden, _] = telethon_files(&dir);
    fs81_sentinels(root.path(), &dir);
    let key = random_key();
    let mut holder = Fs81Holder::nine_x(&live, &golden, &key);
    // 9.x's backup is a valid file: falling back to it would import.
    assert!(golden.is_file());
    assert!(fs::metadata(fs81_wal(&live)).unwrap().len() > 0);
    let before = fs81_tree(root.path());

    let (result, copies) = fs81_counted_import(&dir).await;
    assert!(
        matches!(result, Err(Error::SessionInUse(WAL_PRESENT))),
        "{result:?}"
    );
    assert_eq!(copies, 0, "nothing is copied from a file 9.x has open");
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree(root.path()), before);

    // 9.x stops cleanly: SQLite removes the log, and the next start imports
    // the live head (pts 41), not the backup's (pts 40).
    holder.stop();
    assert!(!fs81_wal(&live).exists() && !fs81_shm(&live).exists());
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert_eq!(native(&dir).await.2.pts, 41);
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_9x_right_after_its_checkpoint_with_an_empty_log_stops_the_first_start() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("empty81");
    let [live, golden, _] = telethon_files(&dir);
    fs81_sentinels(root.path(), &dir);
    fs81_other_backup(&dir, 443).await;
    let key = random_key();
    let mut holder = Fs81Holder::spawn(&live, &golden, &key, "new", "wal", "truncated");
    // The moment before 9.x copies its backup: the log exists but is empty.
    assert_eq!(fs::metadata(fs81_wal(&live)).unwrap().len(), 0);
    let before = fs81_tree(root.path());

    let (result, copies) = fs81_counted_import(&dir).await;
    assert!(
        matches!(result, Err(Error::SessionInUse(WAL_PRESENT))),
        "{result:?}"
    );
    assert_eq!(copies, 0);
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree(root.path()), before);

    holder.next();
    holder.expect("ready");
    holder.stop();
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert_eq!(native(&dir).await.2.pts, 41);
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_9x_killed_with_the_file_open_stops_the_first_start_until_it_runs_once() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("killed81");
    let [live, golden, _] = telethon_files(&dir);
    fs81_sentinels(root.path(), &dir);
    let key = random_key();
    Fs81Holder::nine_x(&live, &golden, &key).kill();
    // A killed process cannot remove its log.
    assert!(fs81_wal(&live).is_file());
    let before = fs81_tree(root.path());

    let (result, copies) = fs81_counted_import(&dir).await;
    assert_eq!(copies, 0);
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree(root.path()), before);
    // The message says what was seen, then the remedy.
    assert_eq!(
        result.map(|_| ()).unwrap_err().to_string(),
        "Telethon session may be in use: a -wal file is present next to it, so 9.x may still have it \
         open. Stop 9.x. If 9.x is already stopped, start and stop it once so SQLite can check \
         the log in, then try again"
    );

    // Following it: 9.x starts (replays the log, commits once more) and stops.
    Fs81Holder::spawn(&live, &golden, &key, "open", "wal", "ready").stop();
    assert!(!fs81_wal(&live).exists() && !fs81_shm(&live).exists());
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert_eq!(
        native(&dir).await.2.pts,
        42,
        "the killed run's commit survived"
    );
}

/// Hook for BEFORE_PUBLISH: 9.x starts on the live file and stays up.
#[cfg(unix)]
fn fs81_9x_starts_late(path: &Path) {
    if path.extension().is_some_and(|e| e == "session") {
        let golden = PathBuf::from(format!("{}.authenticated", path.display()));
        let holder = Fs81Holder::spawn(path, &golden, &[0; 256], "open", "wal", "ready");
        FS81_LATE.with(|late| *late.borrow_mut() = Some(holder));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_9x_that_opens_the_file_before_publication_stops_the_first_start() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("late81");
    let [live, ..] = telethon_files(&dir);
    fs81_sentinels(root.path(), &dir);
    let key = random_key();
    // A stopped 9.x leaves its file in WAL mode, with no log.
    let mut db = telethon(
        &live,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &key,
        },
    )
    .await;
    sqlx::raw_sql("PRAGMA journal_mode = WAL")
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    assert!(!fs81_wal(&live).exists());
    let volatile = ["late81.session-wal", "late81.session-shm"];
    let before = fs81_tree_without(root.path(), &[], &volatile);

    BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = Some(fs81_9x_starts_late));
    let (result, copies) = fs81_counted_import(&dir).await;
    BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = None);
    let mut holder = FS81_LATE
        .with(|late| late.borrow_mut().take())
        .expect("the hook started 9.x");

    assert!(
        matches!(result, Err(Error::SessionInUse(WAL_PRESENT))),
        "{result:?}"
    );
    // One copy, which was stable: only the check before publication saw 9.x.
    assert_eq!(copies, 1);
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());
    assert_eq!(fs81_tree_without(root.path(), &[], &volatile), before);

    holder.stop();
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
}

// ---- firststart81 r4: the backup fallback, the final window, symlinks ----

/// Hook for BEFORE_PUBLISH: 9.x starts as it does after losing its live
/// file. It copies its backup to the live path and opens it, in WAL mode.
#[cfg(unix)]
fn fs81_9x_restores_and_opens(source: &Path) {
    let live = FS81_LIVE
        .with(|l| l.borrow().clone())
        .expect("live path set");
    fs::copy(source, &live).unwrap();
    let holder = Fs81Holder::spawn(&live, source, &[0; 256], "open", "wal", "ready");
    FS81_LATE.with(|late| *late.borrow_mut() = Some(holder));
}

/// Hook for BEFORE_PUBLISH: 9.x has restored its live file, not opened it yet.
#[cfg(unix)]
fn fs81_9x_restores_only(source: &Path) {
    let live = FS81_LIVE
        .with(|l| l.borrow().clone())
        .expect("live path set");
    fs::copy(source, &live).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_9x_that_starts_on_the_live_path_while_a_backup_is_imported_stops_it() {
    let hooks: [Fs81Hook; 2] = [
        (fs81_9x_restores_and_opens, WAL_PRESENT),
        (fs81_9x_restores_only, CHANGED),
    ];
    for (round, (hook, want)) in hooks.into_iter().enumerate() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("restore81");
        let [live, golden, _] = telethon_files(&dir);
        fs81_sentinels(root.path(), &dir);
        let key = random_key();
        // A stopped 9.x whose live file is gone: only its valid backup is
        // left, in WAL mode as 9.x leaves it, with no log.
        let mut db = telethon(
            &golden,
            Fixture {
                version: 8,
                dc: 2,
                address: "149.154.167.51",
                port: 443,
                key: &key,
            },
        )
        .await;
        sqlx::raw_sql("PRAGMA journal_mode = WAL")
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        assert!(!live.exists() && !fs81_wal(&golden).exists());

        FS81_LIVE.with(|l| *l.borrow_mut() = Some(live.clone()));
        BEFORE_PUBLISH.with(|h| *h.borrow_mut() = Some(hook));
        let result = import_if_missing(&dir).await;
        BEFORE_PUBLISH.with(|h| *h.borrow_mut() = None);
        let holder = FS81_LATE.with(|late| late.borrow_mut().take());

        assert!(
            matches!(&result, Err(Error::SessionCandidate { path, source })
                if *path == real_path(&live) && matches!(**source, Error::SessionInUse(m) if m == want)),
            "round {round}: {result:?}"
        );
        assert!(!dir.exists(), "round {round}");
        assert!(fs81_leftovers(root.path()).is_empty(), "round {round}");
        // 9.x stops: the next start imports the live file it restored.
        if let Some(mut holder) = holder {
            holder.stop();
        }
        let imported = import_if_missing(&dir).await.unwrap().unwrap();
        assert_eq!(imported.auth_key_id, key_id(&key), "round {round}");
    }
}

/// Hook for BEFORE_PUBLISH: only the source's mtime moves.
#[cfg(unix)]
fn fs81_touch(source: &Path) {
    let mtime = fs::metadata(source).unwrap().modified().unwrap();
    let file = fs::File::options().write(true).open(source).unwrap();
    file.set_modified(mtime + std::time::Duration::from_secs(1))
        .unwrap();
}

/// Hook for BEFORE_PUBLISH: the source is replaced by a copy with the same
/// bytes, size and mtime. Only its inode differs.
#[cfg(unix)]
fn fs81_swap_inode(source: &Path) {
    let mtime = fs::metadata(source).unwrap().modified().unwrap();
    let swap = source.with_extension("fs81-swap");
    fs::copy(source, &swap).unwrap();
    fs::File::options()
        .write(true)
        .open(&swap)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::rename(&swap, source).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_source_that_changes_after_a_stable_copy_is_not_published() {
    use std::os::unix::fs::MetadataExt;
    let hooks: [Fs81Hook; 2] = [(fs81_touch, "mtime"), (fs81_swap_inode, "inode")];
    for (hook, what) in hooks {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("window81");
        let [live, ..] = telethon_files(&dir);
        let key = random_key();
        telethon(
            &live,
            Fixture {
                version: 8,
                dc: 2,
                address: "149.154.167.51",
                port: 443,
                key: &key,
            },
        )
        .await
        .close()
        .await
        .unwrap();
        let before = fs::metadata(&live).unwrap();

        BEFORE_PUBLISH.with(|h| *h.borrow_mut() = Some(hook));
        let result = import_if_missing(&dir).await;
        BEFORE_PUBLISH.with(|h| *h.borrow_mut() = None);

        // The hook changed exactly what it names.
        let after = fs::metadata(&live).unwrap();
        assert_eq!(after.len(), before.len(), "{what}");
        assert_eq!(
            after.modified().unwrap() != before.modified().unwrap(),
            what == "mtime"
        );
        assert_eq!(after.ino() != before.ino(), what == "inode");
        assert!(
            matches!(&result, Err(Error::SessionInUse(m)) if *m == CHANGED),
            "{what}: {result:?}"
        );
        assert!(!dir.exists(), "{what}");
        assert!(fs81_leftovers(root.path()).is_empty(), "{what}");
        // Nothing moves any more: the next start imports.
        let imported = import_if_missing(&dir).await.unwrap().unwrap();
        assert_eq!(imported.auth_key_id, key_id(&key), "{what}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_symlinked_session_is_checked_where_sqlite_keeps_its_log() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    fs::create_dir(&real).unwrap();
    let target = real.join("data.session");
    let dir = root.path().join("link81");
    let [live, golden, _] = telethon_files(&dir);
    std::os::unix::fs::symlink(&target, &live).unwrap();
    let key = random_key();
    // 9.x opens the configured path, which is the link.
    let mut holder = Fs81Holder::nine_x(&live, &golden, &key);
    // SQLite resolved the link: its log sits beside the real file only.
    assert!(fs81_wal(&target).is_file());
    assert!(!fs81_wal(&live).exists());

    let (result, copies) = fs81_counted_import(&dir).await;
    assert!(
        matches!(&result, Err(Error::SessionInUse(m)) if *m == WAL_PRESENT),
        "{result:?}"
    );
    assert_eq!(copies, 0);
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());

    holder.stop();
    assert!(!fs81_wal(&target).exists());
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert_eq!(native(&dir).await.2.pts, 41);
    assert!(
        fs::symlink_metadata(&live)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// A closed Telethon session with `key`, as a stopped 9.x leaves it.
async fn fs81_session(path: &Path, key: &[u8; 256]) {
    telethon(
        path,
        Fixture {
            version: 8,
            dc: 2,
            address: "127.0.0.1",
            port: 443,
            key,
        },
    )
    .await
    .close()
    .await
    .unwrap();
}

/// A 9.x that holds its session lock (9.x PR #716): a `python3` process with
/// `flock(LOCK_EX | LOCK_NB)` on `.tg-archive.lock` in `folder`, the call 9.x
/// makes. The lock ends with the process, on drop. The test fails, never
/// skips, without `python3`.
#[cfg(unix)]
struct Fs81Lock {
    child: std::process::Child,
}

#[cfg(unix)]
impl Fs81Lock {
    fn hold(folder: &Path) -> Self {
        // The name 9.x uses, spelled out: a wrong LOCK_FILE must fail here.
        Self::hold_named(folder, ".tg-archive.lock")
    }

    fn hold_named(folder: &Path, name: &str) -> Self {
        use std::io::BufRead;
        let mut child = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import fcntl, os, sys\n\
                 fd = os.open(sys.argv[1], os.O_RDWR | os.O_CREAT, 0o600)\n\
                 fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)\n\
                 print('locked', flush=True)\n\
                 sys.stdin.readline()\n",
            )
            .arg(folder.join(name))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("python3 is required: this test must not pass without its lock holder");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "locked", "python3 lock holder");
        Self { child }
    }
}

#[cfg(unix)]
impl Drop for Fs81Lock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
thread_local! {
    /// Copies of any file, backups included, made on this test's thread.
    static FS81_ANY_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Hook for DURING_COPY: counts every copy, whatever the source.
#[cfg(unix)]
fn fs81_count_any_copy(_: &Path) {
    FS81_ANY_COPIES.with(|n| n.set(n.get() + 1));
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_9x_holding_its_session_lock_stops_the_first_start_before_any_copy() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("lock81");
    let [live, ..] = telethon_files(&dir);
    fs81_sentinels(root.path(), &dir);
    let key = random_key();
    fs81_session(&live, &key).await;
    // A valid backup with another key: falling back to it would import.
    fs81_other_backup(&dir, 443).await;
    let holder = Fs81Lock::hold(root.path());
    let before = fs81_tree(root.path());

    // Round 1: the live file is there. Round 2: only the backup is, so the
    // folder comes from the live path's parent.
    let aside = root.path().join("aside.session");
    for round in [1, 2] {
        if round == 2 {
            fs::rename(&live, &aside).unwrap();
        }
        FS81_ANY_COPIES.with(|n| n.set(0));
        DURING_COPY.with(|hook| *hook.borrow_mut() = Some(fs81_count_any_copy));
        let result = import_if_missing(&dir).await;
        DURING_COPY.with(|hook| *hook.borrow_mut() = None);
        let copies = FS81_ANY_COPIES.with(|n| n.get());
        assert!(
            matches!(&result, Err(Error::SessionInUse(m)) if *m == LOCK_HELD),
            "round {round}: {result:?}"
        );
        assert_eq!(copies, 0, "round {round}");
        assert!(!dir.exists(), "round {round}");
        assert!(fs81_leftovers(root.path()).is_empty(), "round {round}");
    }
    fs::rename(&aside, &live).unwrap();
    assert_eq!(fs81_tree(root.path()), before);
    // The explicit import checks the same lock.
    let explicit = root.path().join("explicit");
    let result = import(&live, &explicit).await;
    assert!(
        matches!(&result, Err(Error::SessionInUse(m)) if *m == LOCK_HELD),
        "{result:?}"
    );
    assert!(!explicit.exists());

    // 9.x stops: its lock ends with it, and the next start imports the live key.
    drop(holder);
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    // The lock file stays, empty, as 9.x expects.
    assert_eq!(fs::metadata(root.path().join(LOCK_FILE)).unwrap().len(), 0);
}

#[cfg(windows)]
#[test]
fn windows_never_renames_a_store_over_an_existing_one() {
    let root = tempfile::tempdir().unwrap();
    let from = root.path().join("staged");
    fs::create_dir(&from).unwrap();
    fs::write(from.join("new"), b"new").unwrap();
    let to = root.path().join("store");
    fs::create_dir(&to).unwrap();
    // The plain rename, without the check before it: Windows itself refuses
    // to rename a directory over an existing, even empty, one.
    assert!(fs::rename(&from, &to).is_err());
    assert_eq!(
        rename_new(&from, &to).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert!(from.join("new").is_file());
    assert_eq!(fs::read_dir(&to).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_symlinked_session_is_locked_in_the_folder_9x_locks() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    fs::create_dir(&real).unwrap();
    let target = real.join("data.session");
    let key = random_key();
    fs81_session(&target, &key).await;
    let dir = root.path().join("link81");
    let [live, ..] = telethon_files(&dir);
    std::os::unix::fs::symlink(&target, &live).unwrap();
    // 9.x locks the folder of the real file, not the folder of the link.
    let holder = Fs81Lock::hold(&real);

    let result = import_if_missing(&dir).await;
    assert!(
        matches!(&result, Err(Error::SessionInUse(m)) if *m == LOCK_HELD),
        "{result:?}"
    );
    assert!(!dir.exists());

    drop(holder);
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
    assert!(real.join(LOCK_FILE).is_file());
    assert!(!root.path().join(LOCK_FILE).exists());
}

#[cfg(unix)]
thread_local! {
    /// Whether another handle found the session lock held before publication.
    static FS81_LOCK_SEEN: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Hook for BEFORE_PUBLISH: a 9.x that knows the lock starts now. It must
/// find the lock held. `source` is the real path, so its parent is the folder.
#[cfg(unix)]
fn fs81_try_lock_before_publish(source: &Path) {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(source.parent().unwrap().join(LOCK_FILE))
        .unwrap();
    let held = matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock));
    FS81_LOCK_SEEN.with(|seen| seen.set(Some(held)));
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_the_first_start_holds_the_session_lock_until_the_store_is_published() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("hold81");
    let [live, ..] = telethon_files(&dir);
    let key = random_key();
    fs81_session(&live, &key).await;

    FS81_LOCK_SEEN.with(|seen| seen.set(None));
    BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = Some(fs81_try_lock_before_publish));
    let result = import_if_missing(&dir).await;
    BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(result.unwrap().unwrap().auth_key_id, key_id(&key));
    assert_eq!(
        FS81_LOCK_SEEN.with(|seen| seen.get()),
        Some(true),
        "a 9.x that started during the import would have run"
    );
    // Released after the import, and the file is still there.
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.path().join(LOCK_FILE))
        .unwrap();
    file.try_lock().unwrap();
}

#[cfg(unix)]
#[test]
fn firststart81_the_lock_falls_back_only_where_the_file_system_cannot_lock() {
    let os = std::io::Error::from_raw_os_error;
    for code in [libc::ENOLCK, libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS] {
        assert!(locking_unsupported(&os(code)), "{code}");
    }
    for code in [libc::EACCES, libc::EIO, libc::ENOSPC, libc::EBADF] {
        assert!(!locking_unsupported(&os(code)), "{code}");
    }
    // 9.x falls back on those codes only, never on an error without one.
    assert!(!locking_unsupported(
        &std::io::ErrorKind::Unsupported.into()
    ));
    assert!(!locking_unsupported(&std::io::Error::other("no code")));
}

#[cfg(windows)]
#[test]
fn firststart81_the_lock_falls_back_only_where_the_file_system_cannot_lock() {
    let os = std::io::Error::from_raw_os_error;
    // ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED, as in 9.x.
    for code in [1, 50] {
        assert!(locking_unsupported(&os(code)), "{code}");
    }
    // ERROR_ACCESS_DENIED and ERROR_CALL_NOT_IMPLEMENTED refuse.
    for code in [5, 120] {
        assert!(!locking_unsupported(&os(code)), "{code}");
    }
    assert!(!locking_unsupported(
        &std::io::ErrorKind::Unsupported.into()
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_lock_file_that_cannot_be_opened_stops_the_first_start() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("noopen81");
    let [live, ..] = telethon_files(&dir);
    let key = random_key();
    fs81_session(&live, &key).await;
    fs81_other_backup(&dir, 443).await;
    let lock = root.path().join(LOCK_FILE);
    fs::write(&lock, b"").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::OpenOptions::new().write(true).open(&lock).is_ok() {
        println!("FS81-SKIP unopenable lock file: running as root");
        return;
    }

    let (result, copies) = fs81_counted_import(&dir).await;
    assert!(
        matches!(&result, Err(Error::File(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{result:?}"
    );
    assert_eq!(copies, 0);
    assert!(!dir.exists());
    assert!(fs81_leftovers(root.path()).is_empty());

    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
}

#[tokio::test]
async fn firststart81_two_accounts_in_one_folder_import_at_the_same_time() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = (root.path().join("one81"), root.path().join("two81"));
    let (key_a, key_b) = (random_key(), random_key());
    fs81_session(&telethon_files(&a)[0], &key_a).await;
    fs81_session(&telethon_files(&b)[0], &key_b).await;
    let (ra, rb) = tokio::join!(import_if_missing(&a), import_if_missing(&b));
    assert_eq!(ra.unwrap().unwrap().auth_key_id, key_id(&key_a));
    assert_eq!(rb.unwrap().unwrap().auth_key_id, key_id(&key_b));
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_dangling_session_symlink_stops_the_first_start() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dangle81");
    let [live, ..] = telethon_files(&dir);
    // 9.x would lock the folder of the missing target, which v10 cannot find.
    std::os::unix::fs::symlink(root.path().join("gone").join("data.session"), &live).unwrap();
    // A valid backup: falling back to it would import.
    fs81_other_backup(&dir, 443).await;
    // fs81_tree would follow the dangling link, so compare the names.
    let names = || {
        let mut names: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = names();

    let result = import_if_missing(&dir).await;
    assert!(
        matches!(&result, Err(Error::InvalidSession(m)) if *m == DANGLING),
        "{result:?}"
    );
    let explicit = import(&telethon_files(&dir)[1], &dir).await;
    assert!(
        matches!(&explicit, Err(Error::SessionCandidate { path, source })
            if *path == telethon_files(&dir)[0] && matches!(**source, Error::InvalidSession(DANGLING))),
        "{explicit:?}"
    );
    // No store, no staging, no lock file: nothing was created.
    assert_eq!(names(), before);
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_an_explicit_import_locks_the_folder_of_the_account_live_session() {
    let root = tempfile::tempdir().unwrap();
    // The live session is a link into another folder, which 9.x locks.
    let real = root.path().join("real");
    fs::create_dir(&real).unwrap();
    let target = real.join("data.session");
    fs81_session(&target, &random_key()).await;
    let config = root.path().join("config");
    fs::create_dir(&config).unwrap();
    let dir = config.join("work");
    std::os::unix::fs::symlink(&target, &telethon_files(&dir)[0]).unwrap();
    // The file to import sits in a third folder.
    let elsewhere = root.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let source = elsewhere.join("backup.session");
    let key = random_key();
    fs81_session(&source, &key).await;
    let holder = Fs81Lock::hold(&real);

    let result = import(&source, &dir).await;
    assert!(
        matches!(&result, Err(Error::SessionInUse(m)) if *m == LOCK_HELD),
        "{result:?}"
    );
    assert!(!dir.exists());

    drop(holder);
    assert_eq!(
        import(&source, &dir).await.unwrap().auth_key_id,
        key_id(&key)
    );
    assert!(!elsewhere.join(LOCK_FILE).exists());
}

#[cfg(unix)]
thread_local! {
    /// For each candidate tried, whether another handle found the lock held.
    static FS81_CANDIDATES: std::cell::RefCell<Vec<bool>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Hook for BEFORE_CANDIDATE: a 9.x that knows the lock starts now.
#[cfg(unix)]
fn fs81_try_lock_before_candidate(live: &Path) {
    let folder = fs::canonicalize(live.parent().unwrap()).unwrap();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(folder.join(LOCK_FILE))
        .unwrap();
    let held = matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock));
    FS81_CANDIDATES.with(|seen| seen.borrow_mut().push(held));
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_the_lock_is_held_across_the_live_file_and_its_backups() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("cand81");
    let [live, golden, _] = telethon_files(&dir);
    // A damaged live file, so the import moves on to the backup.
    fs::write(&live, b"not a database").unwrap();
    let key = random_key();
    fs81_session(&golden, &key).await;

    FS81_CANDIDATES.with(|seen| seen.borrow_mut().clear());
    BEFORE_CANDIDATE.with(|hook| *hook.borrow_mut() = Some(fs81_try_lock_before_candidate));
    let result = import_if_missing(&dir).await;
    BEFORE_CANDIDATE.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(result.unwrap().unwrap().auth_key_id, key_id(&key));
    assert_eq!(
        FS81_CANDIDATES.with(|seen| seen.borrow().clone()),
        [true, true],
        "a 9.x could start between the live file and its backup"
    );
}

// Unix limits each name to 255 bytes. On Windows the 260-character path
// limit comes first, so the fixture cannot create its own file. 9.14.2 on
// Windows meets the same path limit.
#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_name_too_long_only_for_the_backups_still_imports_the_live_file() {
    let root = tempfile::tempdir().unwrap();
    // `<name>.session` and its `-journal` fit in 255 bytes,
    // `<name>.session.authenticated` does not: probing it fails.
    let dir = root.path().join("n".repeat(238));
    let [live, golden, _] = telethon_files(&dir);
    assert!(golden.file_name().unwrap().len() > 255);
    let key = random_key();
    fs81_session(&live, &key).await;

    let result = import_if_missing(&dir).await;
    assert_eq!(result.unwrap().unwrap().auth_key_id, key_id(&key));
}

#[cfg(unix)]
#[tokio::test]
async fn imports_when_only_the_rollback_journal_name_is_too_long() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("n".repeat(241));
    let [live, _, _] = telethon_files(&dir);
    // The session and its WAL fit in 255 bytes, but its rollback journal cannot.
    assert!(sidecar(&live, "-wal").file_name().unwrap().len() <= 255);
    assert!(sidecar(&live, "-journal").file_name().unwrap().len() > 255);
    let key = random_key();
    let short = root.path().join("short.session");
    fs81_session(&short, &key).await;
    fs::rename(short, live).unwrap();

    let imported = import_if_missing(&dir).await.unwrap().unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_an_explicit_import_reports_an_existing_store_even_while_9x_runs() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("exists81");
    fs::create_dir(store_dir(&dir)).unwrap();
    let source = root.path().join("backup.session");
    fs81_session(&source, &random_key()).await;
    let _holder = Fs81Lock::hold(root.path());

    let result = import(&source, &dir).await;
    assert!(
        matches!(&result, Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "{result:?}"
    );
}

thread_local! {
    /// Candidates tried so far on this test's thread.
    static FS81_TRIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The configured live link and the folder it is moved to.
    static FS81_RELINK: std::cell::RefCell<Option<(PathBuf, PathBuf)>> =
        const { std::cell::RefCell::new(None) };
}

/// Hook for BEFORE_CANDIDATE: before the backup is tried, an older 9.x
/// restores the live file from it (`shutil.copy2`, its first backup tier).
fn fs81_restore_live_before_backup(live: &Path) {
    let tried = FS81_TRIED.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    if tried == 2 {
        let mut golden = live.as_os_str().to_owned();
        golden.push(".authenticated");
        fs::copy(PathBuf::from(golden), live).unwrap();
    }
}

#[tokio::test]
async fn firststart81_a_live_file_restored_before_its_backup_is_tried_stops_the_import() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("restore81");
    let [live, golden, _] = telethon_files(&dir);
    // A damaged live file, so the import moves on to the backup.
    fs::write(&live, b"not a database").unwrap();
    fs81_session(&golden, &random_key()).await;

    FS81_TRIED.with(|n| n.set(0));
    BEFORE_CANDIDATE.with(|hook| *hook.borrow_mut() = Some(fs81_restore_live_before_backup));
    let result = import_if_missing(&dir).await;
    BEFORE_CANDIDATE.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(FS81_TRIED.with(|n| n.get()), 2);
    assert!(
        matches!(&result, Err(Error::SessionCandidate { path, source })
            if *path == real_path(&live) && matches!(**source, Error::SessionInUse(CHANGED))),
        "{result:?}"
    );
    assert!(!store_dir(&dir).exists());
}

/// Hook for BEFORE_PUBLISH: the live link now points into another folder.
#[cfg(unix)]
fn fs81_relink_live(_: &Path) {
    let (link, folder) = FS81_RELINK.with(|r| r.borrow().clone().unwrap());
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(folder.join("data.session"), &link).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_live_link_moved_to_another_folder_during_the_import_stops_it() {
    let root = tempfile::tempdir().unwrap();
    let (a, b) = (root.path().join("a"), root.path().join("b"));
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    fs81_session(&a.join("data.session"), &random_key()).await;
    fs81_session(&b.join("data.session"), &random_key()).await;
    let dir = root.path().join("relink81");
    let live = telethon_files(&dir)[0].clone();
    std::os::unix::fs::symlink(a.join("data.session"), &live).unwrap();

    FS81_RELINK.with(|r| *r.borrow_mut() = Some((live, b)));
    BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = Some(fs81_relink_live));
    let result = import_if_missing(&dir).await;
    BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = None);
    assert!(
        matches!(&result, Err(Error::SessionInUse(m)) if *m == CHANGED),
        "{result:?}"
    );
    assert!(!store_dir(&dir).exists());
}

/// Another v10 start holds the folder through a login check longer than any
/// fixed retry: this start waits for it and does not report a running 9.x.
#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_v10_start_holding_the_folder_through_a_slow_login_check_is_waited_for() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("slow81");
    let [live, ..] = telethon_files(&dir);
    let key = random_key();
    fs81_session(&live, &key).await;
    let import = Fs81Lock::hold_named(root.path(), ".tg-archive.import.lock");
    let session = Fs81Lock::hold(root.path());
    let held = std::time::Duration::from_millis(2500);
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(held).await;
        // As a v10 start ends: the 9.x lock first, then its place in the queue.
        drop(session);
        drop(import);
    });
    let started = std::time::Instant::now();
    let imported = import_if_missing(&dir)
        .await
        .expect("another v10 start must be waited for, not reported as 9.x")
        .expect("import should produce a native store");
    assert!(started.elapsed() >= held);
    releaser.await.unwrap();
    assert_eq!(imported.auth_key_id, key_id(&key));
}

/// Only a running 9.x holds `.tg-archive.lock` without the v10 queue lock:
/// it is refused at once, with nothing copied.
#[cfg(unix)]
#[tokio::test]
async fn firststart81_a_9x_lock_holder_is_refused_at_once() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("nine81");
    let [live, ..] = telethon_files(&dir);
    fs81_session(&live, &random_key()).await;
    let _nine = Fs81Lock::hold(root.path());
    let started = std::time::Instant::now();
    let result = import_if_missing(&dir).await;
    let message = result.as_ref().unwrap_err().to_string();
    assert!(!message.starts_with("invalid"), "{message}");
    assert!(
        matches!(&result, Err(Error::SessionInUse(m)) if *m == LOCK_HELD),
        "{result:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "a 9.x lock holder must be refused without waiting: {:?}",
        started.elapsed()
    );
    assert!(!store_dir(&dir).exists());
}

/// `stop` ends the wait for another v10 start, and nothing is staged.
#[cfg(unix)]
#[tokio::test]
async fn firststart81_stop_ends_the_wait_for_another_v10_start() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("stop81");
    let [live, ..] = telethon_files(&dir);
    fs81_session(&live, &random_key()).await;
    let _import = Fs81Lock::hold_named(root.path(), ".tg-archive.import.lock");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stage_if_missing(
            &dir,
            tokio::time::sleep(std::time::Duration::from_millis(200)),
        ),
    )
    .await
    .expect("stop must end the wait");
    assert!(
        matches!(result, Err(Error::Cancelled)),
        "{:?}",
        result.err()
    );
    assert!(!store_dir(&dir).exists());
}

#[tokio::test]
async fn firststart81_concurrent_import_child() {
    let Some(dir) = std::env::var_os("TA_FS81_CONCURRENT_DIR") else {
        return;
    };
    let result = import_if_missing(Path::new(&dir)).await;
    assert!(result.is_ok(), "concurrent child import failed: {result:?}");
}

#[tokio::test]
async fn firststart81_two_processes_starting_together_in_one_folder_both_succeed() {
    let root = tempfile::tempdir().unwrap();
    let (a, b, same) = (
        root.path().join("proc_one81"),
        root.path().join("proc_two81"),
        root.path().join("proc_same81"),
    );
    let (key_a, key_b, key_same) = (random_key(), random_key(), random_key());
    fs81_session(&telethon_files(&a)[0], &key_a).await;
    fs81_session(&telethon_files(&b)[0], &key_b).await;
    fs81_session(&telethon_files(&same)[0], &key_same).await;
    let exe = std::env::current_exe().unwrap();

    let spawn_pair = |left: &Path, right: &Path| {
        let mut c1 = std::process::Command::new(&exe);
        c1.env("TA_FS81_CONCURRENT_DIR", left).args([
            "--exact",
            "telethon::tests::firststart81_concurrent_import_child",
        ]);
        let mut c2 = std::process::Command::new(&exe);
        c2.env("TA_FS81_CONCURRENT_DIR", right).args([
            "--exact",
            "telethon::tests::firststart81_concurrent_import_child",
        ]);
        let mut p1 = c1.spawn().unwrap();
        let mut p2 = c2.spawn().unwrap();
        let s1 = p1.wait().unwrap();
        let s2 = p2.wait().unwrap();
        assert!(s1.success(), "first concurrent process failed: {s1}");
        assert!(s2.success(), "second concurrent process failed: {s2}");
    };

    spawn_pair(&a, &b);
    let (_, dcs_a, _, _) = native(&a).await;
    let (_, dcs_b, _, _) = native(&b).await;
    assert_eq!(dcs_a[&2].auth_key, Some(key_a));
    assert_eq!(dcs_b[&2].auth_key, Some(key_b));

    spawn_pair(&same, &same);
    let (_, dcs_same, _, _) = native(&same).await;
    assert_eq!(dcs_same[&2].auth_key, Some(key_same));
}

#[cfg(unix)]
#[tokio::test]
async fn duplicated_session_descriptor_does_not_impersonate_9x() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("logged-out");
    let [main, ..] = telethon_files(&dir);
    telethon(
        &main,
        Fixture {
            version: 8,
            dc: 2,
            address: "149.154.167.51",
            port: 443,
            key: &[],
        },
    )
    .await
    .close()
    .await
    .unwrap();
    let live = session_lock(&main, std::future::pending()).await.unwrap();
    let _duplicate = live._lock.as_ref().unwrap().0.try_clone().unwrap();
    let result = import_watching(&main, &dir, &live).await;
    assert!(matches!(result, Err(Error::Unauthorized)), "{result:?}");
    drop(live);
    let error = crate::Account::resume(&dir, crate::Options::new(1), "10000000000")
        .await
        .err();
    assert!(matches!(error, Some(Error::Unauthorized)), "{error:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn duplicated_import_descriptor_does_not_block_the_queue() {
    let root = tempfile::tempdir().unwrap();
    let main = root.path().join("test.session");
    let live = session_lock(&main, std::future::pending()).await.unwrap();
    let _duplicate = live._import.as_ref().unwrap().0.try_clone().unwrap();
    drop(live);
    let next = lock_file(root.path(), IMPORT_LOCK_FILE).unwrap();
    next.try_lock().expect("import lock still held after drop");
}

#[tokio::test]
async fn unreadable_optional_entities_keep_the_live_login() {
    const CHILD: &str = "TA_TEST_BAD_ENTITY_QUERY";
    if std::env::var_os(CHILD).is_some() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("acct");
        let [live, older, _] = telethon_files(&dir);
        let key = random_key();
        fs81_session(&live, &key).await;
        fs81_session(&older, &random_key()).await;
        let mut db = connect(&live).await;
        sqlx::query("ALTER TABLE entities DROP COLUMN hash")
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        let imported = import_if_missing(&dir).await.unwrap().unwrap();
        assert!(
            imported.auth_key_id == key_id(&key),
            "unreadable peers replaced the live login"
        );
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "telethon::tests::unreadable_optional_entities_keep_the_live_login",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    assert_eq!(
        err.matches("WARNING: Could not read Telethon entities")
            .count(),
        1,
        "{err}"
    );
}

#[cfg(unix)]
fn check_mode_output(name: &str, ignore: bool) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            &format!("telethon::tests::{name}"),
            "--nocapture",
        ])
        .env("TA_TEST_MODE_DIR", &dir);
    if ignore {
        child.env("TA_TEST_IGNORE_STORE_CHMOD", "1");
    }
    let output = child.output().unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    let path = dir.display();
    let expected = if ignore {
        format!(
            "WARNING: Session store {path} holds the Telegram login key. Use chmod 700 on the directory and chmod 600 on its files, or mount exFAT/NTFS-3g with dmask=0077,fmask=0177 or SMB/CIFS with dir_mode=0700,file_mode=0600."
        )
    } else {
        format!("INFO: Tightened session store {path} from 0755 to 0700.")
    };
    let lines: Vec<_> = err
        .lines()
        .filter(|s| s.contains("INFO:") || s.contains("WARNING:"))
        .collect();
    assert_eq!(lines, [expected], "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn owned_store_tightens_once() {
    use std::os::unix::fs::PermissionsExt;
    let Some(dir) = std::env::var_os("TA_TEST_MODE_DIR").map(PathBuf::from) else {
        return check_mode_output("owned_store_tightens_once", false);
    };
    store::open(&dir, true)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..2 {
        store::open(&dir, false)
            .await
            .expect("0755 must allow startup")
            .close()
            .await
            .unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ignored_chmod_warns_once_and_allows_startup() {
    use std::os::unix::fs::PermissionsExt;
    let Some(dir) = std::env::var_os("TA_TEST_MODE_DIR").map(PathBuf::from) else {
        return check_mode_output("ignored_chmod_warns_once_and_allows_startup", true);
    };
    store::open(&dir, true)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..2 {
        store::open(&dir, false)
            .await
            .expect("ignored chmod must allow startup")
            .close()
            .await
            .unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o755);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn exfat_modes_allow_import_and_reopen() {
    use std::os::unix::fs::PermissionsExt;
    let Some(dir) = std::env::var_os("TA_TEST_MODE_DIR").map(PathBuf::from) else {
        return check_mode_output("exfat_modes_allow_import_and_reopen", true);
    };
    let [live, ..] = telethon_files(&dir);
    let key = random_key();
    fs81_session(&live, &key).await;
    fs::set_permissions(&live, fs::Permissions::from_mode(0o777)).unwrap();
    let staged = stage_if_missing(&dir, std::future::pending())
        .await
        .unwrap()
        .unwrap();
    // Simulate the mount's mode masks before the trial open and publish.
    fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o755)).unwrap();
    for entry in fs::read_dir(staged.path()).unwrap() {
        fs::set_permissions(entry.unwrap().path(), fs::Permissions::from_mode(0o777)).unwrap();
    }
    let trial = store::open_at(&staged.path(), false, &dir).await.unwrap();
    trial.close().await.unwrap();
    let imported = staged.publish().unwrap();
    assert!(imported.auth_key_id == key_id(&key));
    let (home, dcs, _, store) = native(&dir).await;
    assert!(dcs[&home].auth_key.as_ref() == Some(&key));
    store.close().await.unwrap();
    assert_eq!(live.metadata().unwrap().permissions().mode() & 0o777, 0o777);
}

#[tokio::test]
async fn a_changing_authenticated_backup_stops_before_the_older_backup() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("changing");
    let [_, backup, older] = telethon_files(&dir);
    fs81_session(&backup, &random_key()).await;
    fs81_session(&older, &random_key()).await;
    fn change(path: &Path) {
        if path.extension().is_some_and(|e| e == "authenticated") {
            use std::io::Write;
            fs::OpenOptions::new()
                .append(true)
                .open(path)
                .unwrap()
                .write_all(&[0])
                .unwrap();
        }
    }
    for hook in [&BEFORE_PUBLISH, &DURING_COPY] {
        hook.with(|f| *f.borrow_mut() = Some(change));
        let result = import_if_missing(&dir).await;
        hook.with(|f| *f.borrow_mut() = None);
        assert!(
            matches!(&result, Err(Error::SessionCandidate { path, source })
                if *path == real_path(&backup) && matches!(**source, Error::SessionInUse(CHANGED))),
            "{result:?}"
        );
        assert!(!dir.exists());
    }
}

/// A staging folder as a killed import leaves it: its lock file is not locked.
fn leftover(parent: &Path, name: &str) -> PathBuf {
    let folder = parent.join(format!("{STAGING}{name}"));
    fs::create_dir_all(folder.join("store")).unwrap();
    fs::write(folder.join("telethon.sqlite"), b"synthetic key").unwrap();
    fs::write(folder.join(STAGING_LOCK), format!("{STAGING}{name}")).unwrap();
    folder
}

/// Only what an import of ours made goes. Everything else stays as it is.
#[tokio::test]
async fn a_folder_that_no_import_made_is_kept() {
    let root = tempfile::tempdir().unwrap();
    // A recovery copy that the operator named like a staging folder.
    let recovered = root.path().join(format!("{STAGING}recovered"));
    fs::create_dir(&recovered).unwrap();
    plain_session(&recovered.join("saved")).await;
    let source = recovered.join("telethon.sqlite");
    fs::rename(recovered.join("saved.session"), &source).unwrap();
    fs::write(recovered.join("notes"), b"foreign").unwrap();
    let only_key = root.path().join(format!("{STAGING}only-key"));
    fs::create_dir(&only_key).unwrap();
    fs::copy(&source, only_key.join("telethon.sqlite")).unwrap();
    let odd = root.path().join(format!("{STAGING}odd"));
    fs::create_dir_all(odd.join("telethon.sqlite")).unwrap();
    fs::write(odd.join(STAGING_LOCK), format!("{STAGING}odd")).unwrap();
    // Ours once, then renamed, or with a foreign file.
    let renamed = root.path().join(format!("{STAGING}renamed"));
    fs::rename(leftover(root.path(), "old"), &renamed).unwrap();
    for (name, file) in [("top", "foreign"), ("inner", "store/foreign")] {
        fs::write(leftover(root.path(), name).join(file), b"foreign").unwrap();
    }
    // Ours, but the source of this import.
    let used = leftover(root.path(), "used");
    fs::copy(&source, used.join("telethon.sqlite")).unwrap();
    let ours = leftover(root.path(), "ours");

    let tree = || {
        let (mut found, mut dirs) = (Vec::new(), vec![root.path().to_path_buf()]);
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let text = path.to_string_lossy();
                if text.contains(STAGING) && !path.starts_with(&ours) {
                    found.push(path.clone());
                }
                if path.is_dir() {
                    dirs.push(path);
                }
            }
        }
        found.sort();
        found
    };
    let before = tree();
    import(&used.join("telethon.sqlite"), &root.path().join("one"))
        .await
        .unwrap();
    assert!(!ours.exists());
    assert_eq!(tree(), before);
    import(&source, &root.path().join("two")).await.unwrap();
    // No source to protect now, so the one that is ours goes at last.
    assert!(!used.exists());
    let kept: Vec<_> = before
        .into_iter()
        .filter(|path| !path.starts_with(&used))
        .collect();
    assert_eq!(tree(), kept);
}

async fn plain_session(dir: &Path) {
    let [source, ..] = telethon_files(dir);
    let key = random_key();
    let fixture = Fixture {
        version: 8,
        dc: 2,
        address: "149.154.167.51",
        port: 443,
        key: &key,
    };
    telethon(&source, fixture).await.close().await.unwrap();
}

#[tokio::test]
async fn an_import_and_a_later_start_delete_what_a_killed_import_left() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("acct");
    plain_session(&dir).await;
    let other = root.path().join("unrelated");
    fs::create_dir(&other).unwrap();
    fs::write(root.path().join(format!("{STAGING}file")), b"kept").unwrap();
    #[cfg(unix)]
    let target = {
        let outside = tempfile::tempdir().unwrap();
        let target = leftover(outside.path(), "target");
        std::os::unix::fs::symlink(&target, root.path().join(format!("{STAGING}link"))).unwrap();
        (outside, target)
    };
    let left = leftover(root.path(), "before");
    import_if_missing(&dir).await.unwrap().unwrap();
    assert!(!left.exists());
    // Killed between the publish and the removal: the store is complete.
    let left = leftover(root.path(), "after");
    assert!(import_if_missing(&dir).await.unwrap().is_none());
    assert!(!left.exists());
    assert!(other.exists() && root.path().join(format!("{STAGING}file")).exists());
    #[cfg(unix)]
    assert!(target.1.join("telethon.sqlite").exists());
}

/// The import locks follow the real Telethon file, so an account whose file is
/// a link elsewhere does not queue with the others that share its parent.
#[cfg(unix)]
#[tokio::test]
async fn a_running_import_of_another_account_keeps_its_staging_folder() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    plain_session(&elsewhere.path().join("one")).await;
    let one = root.path().join("one");
    std::os::unix::fs::symlink(
        elsewhere.path().join("one.session"),
        root.path().join("one.session"),
    )
    .unwrap();
    let two = root.path().join("two");
    plain_session(&two).await;
    let running = stage_if_missing(&one, std::future::pending()).await;
    let running = running.unwrap().unwrap();
    // While it imports, and at a start with a complete store.
    import_if_missing(&two).await.unwrap().unwrap();
    assert!(import_if_missing(&two).await.unwrap().is_none());
    assert!(running.path().join("session.sqlite").exists());
    running.publish().unwrap();
    assert!(one.join("session.sqlite").exists());
    assert!(fs81_staging_left(root.path()).is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_leftover_that_cannot_be_deleted_does_not_stop_the_import() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("acct");
    plain_session(&dir).await;
    let left = leftover(root.path(), "stuck");
    fs::set_permissions(&left, fs::Permissions::from_mode(0o500)).unwrap();
    let imported = import_if_missing(&dir).await;
    fs::set_permissions(&left, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(imported.unwrap().is_some());
}
