// SPDX-License-Identifier: GPL-3.0-or-later
//! An advisory marker on the archive mount identifies the database independently
//! of the viewer's connection. Never use the marker to select a database.
use crate::{Database, Error, HEAD, Result, schema::Session, settings::archive_url};
use serde_json::{Value, json};
use sqlx::{postgres::PgConnectOptions, sqlite::SqliteConnectOptions};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

const MARKER: &str = ".telegram-archive-database.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileId {
    Unix { device: u64, inode: u64 },
    Windows { volume: u64, index: u64 },
}

impl FileId {
    fn to_json(self) -> Value {
        match self {
            Self::Unix { device, inode } => json!({"device": device, "inode": inode}),
            Self::Windows { volume, index } => json!({"volume": volume, "index": index}),
        }
    }

    fn from_json(value: &Value) -> Option<Self> {
        let id = &value["identity"];
        if let (Some(device), Some(inode)) = (id["device"].as_u64(), id["inode"].as_u64()) {
            return Some(Self::Unix { device, inode });
        }
        if let (Some(volume), Some(index)) = (id["volume"].as_u64(), id["index"].as_u64()) {
            return Some(Self::Windows { volume, index });
        }
        None
    }
}

enum Location {
    Known(Value),
    Unstamped,
    Unverified,
}

fn postgres(opts: &PgConnectOptions, name: &str, schema: Option<&str>, revision: &str) -> Value {
    let socket = opts.get_socket().and_then(|s| s.to_str());
    let host = socket.unwrap_or_else(|| opts.get_host());
    let mut value = json!({"kind":"postgres","host":host,"port":opts.get_port(),"database":name,"revision":revision});
    if let Some(schema) = schema {
        value["schema"] = Value::String(schema.to_owned());
    }
    // Over TCP, `hostaddr` picks the address instead of resolving `host`.
    // Add it only when set, so earlier markers stay comparable. The lossy
    // URL is read for this one parameter and never stored.
    if socket.is_none()
        // Render a copy with a plain role and host: SQLx writes both into the
        // URL without escaping them, and a `:` or `/` there makes it invalid.
        && let Some((_, addr)) = sqlx::ConnectOptions::to_url_lossy(
            &opts.clone().username("archive").password("").host("localhost"),
        )
        .query_pairs()
        .find(|(key, _)| key == "hostaddr")
    {
        value["hostaddr"] = Value::String(addr.into_owned());
    }
    value
}

fn canonical_sqlite_path(file: &Path) -> Result<PathBuf> {
    fs::canonicalize(file)
        // A missing file can still have a parent reached through a symlink
        // (for example /var on macOS). Keep that path comparable with the marker.
        .or_else(|_| match (file.parent(), file.file_name()) {
            (Some(dir), Some(name)) => fs::canonicalize(dir).map(|dir| dir.join(name)),
            _ => std::path::absolute(file),
        })
        .or_else(|_| std::path::absolute(file))
        .map_err(|_| Error::Open)
}

#[cfg(unix)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    meta.is_file().then_some(FileId::Unix {
        device: meta.dev(),
        inode: meta.ino(),
    })
}

#[cfg(windows)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::ffi::c_void;
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        _low: u32,
        _high: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        _file_attributes: u32,
        _creation_time: FileTime,
        _last_access_time: FileTime,
        _last_write_time: FileTime,
        volume_serial_number: u32,
        _file_size_high: u32,
        _file_size_low: u32,
        _number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut ByHandleFileInformation)
        -> i32;
    }

    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut info = MaybeUninit::<ByHandleFileInformation>::uninit();
    // SAFETY: `file` is a valid open handle for the duration of the call, and
    // `info` points to aligned writable storage matching Win32
    // BY_HANDLE_FILE_INFORMATION.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return None;
    }
    // SAFETY: `GetFileInformationByHandle` returned non-zero and initialized `info`.
    let info = unsafe { info.assume_init() };
    Some(FileId::Windows {
        volume: u64::from(info.volume_serial_number),
        index: (u64::from(info.file_index_high) << 32) | u64::from(info.file_index_low),
    })
}

#[cfg(not(any(unix, windows)))]
fn file_id(_path: &Path) -> Option<FileId> {
    None
}

#[cfg(target_os = "linux")]
fn process_holds_file(id: FileId) -> bool {
    use std::os::unix::fs::MetadataExt;
    let FileId::Unix { device, inode } = id else {
        return false;
    };
    let Ok(entries) = fs::read_dir("/proc/self/fd") else {
        return false;
    };
    entries.flatten().any(|entry| {
        fs::metadata(entry.path())
            .ok()
            .is_some_and(|m| m.is_file() && m.dev() == device && m.ino() == inode)
    })
}

#[cfg(target_os = "macos")]
fn process_holds_file(id: FileId) -> bool {
    use std::mem::ManuallyDrop;
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::fs::MetadataExt;
    let FileId::Unix { device, inode } = id else {
        return false;
    };
    let Ok(entries) = fs::read_dir("/dev/fd") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Some(fd) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<RawFd>().ok())
            .filter(|&fd| fd >= 0)
        else {
            return false;
        };
        // SAFETY: `ManuallyDrop` prevents closing a descriptor we do not own.
        // Calling `fstat` through `metadata()` on an arbitrary fd number is
        // memory-safe and returns Err if closed concurrently.
        let file = ManuallyDrop::new(unsafe { fs::File::from_raw_fd(fd) });
        file.metadata()
            .ok()
            .is_some_and(|m| m.is_file() && m.dev() == device && m.ino() == inode)
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_holds_file(_id: FileId) -> bool {
    true
}

fn sqlite_value(path: &Path, revision: &str, id: Option<FileId>) -> Result<Value> {
    let file = path.to_str().ok_or(Error::InvalidUrl)?;
    let identity = id.map_or(Value::Null, FileId::to_json);
    Ok(json!({"kind":"sqlite","file":file,"revision":revision,"identity":identity}))
}

fn sqlite(file: &Path, revision: &str) -> Result<Value> {
    let path = canonical_sqlite_path(file)?;
    let id = file_id(&path);
    sqlite_value(&path, revision, id)
}

// Identical absolute paths do not establish identity across container mounts.
// Old markers and platforms without comparable file IDs remain advisory.
fn same(saved: &Value, actual: &Value) -> Option<bool> {
    if saved["kind"] != actual["kind"] {
        return Some(false);
    }
    match saved["kind"].as_str() {
        Some("sqlite") => {
            if saved["file"] != actual["file"] || saved["revision"] != actual["revision"] {
                return Some(false);
            }
            match (FileId::from_json(saved), FileId::from_json(actual)) {
                (
                    Some(FileId::Unix {
                        device: d1,
                        inode: i1,
                    }),
                    Some(FileId::Unix {
                        device: d2,
                        inode: i2,
                    }),
                ) => Some((d1, i1) == (d2, i2)),
                (
                    Some(FileId::Windows {
                        volume: v1,
                        index: i1,
                    }),
                    Some(FileId::Windows {
                        volume: v2,
                        index: i2,
                    }),
                ) => Some((v1, i1) == (v2, i2)),
                _ => None,
            }
        }
        Some("postgres") => {
            if saved["host"] != actual["host"]
                || saved["port"] != actual["port"]
                || saved["database"] != actual["database"]
                || saved["revision"] != actual["revision"]
                || saved.get("hostaddr") != actual.get("hostaddr")
            {
                return Some(false);
            }
            match (saved.get("schema"), actual.get("schema")) {
                (Some(a), Some(b)) => Some(a == b),
                // Offline configuration checks do not connect to PostgreSQL and
                // cannot query current_schema().
                (Some(_), None) | (None, None) => Some(true),
                // A legacy marker without a schema cannot confirm a live schema.
                (None, Some(_)) => None,
            }
        }
        _ => Some(saved == actual),
    }
}

/// The reader refuses a larger marker.
const MARKER_LIMIT: usize = 16384;

/// Serialize a marker once, and refuse one the reader would refuse.
fn marker_bytes(value: &Value) -> Result<Vec<u8>> {
    let bytes = value.to_string().into_bytes();
    if bytes.len() > MARKER_LIMIT {
        return Err(Error::Open);
    }
    Ok(bytes)
}

fn read(root: &Path) -> Option<Value> {
    let path = root.join(MARKER);
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MARKER_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MARKER_LIMIT {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value["revision"].as_str()?;
    match value["kind"].as_str()? {
        "postgres" => {
            value["database"].as_str()?;
            value["host"].as_str()?;
            value["port"].as_u64()?;
            if value.get("schema").is_some_and(|v| !v.is_string()) {
                return None;
            }
        }
        "sqlite" => {
            value["file"].as_str()?;
        }
        _ => return None,
    }
    Some(value)
}

impl Database {
    async fn location(&self) -> Result<Location> {
        match self {
            Self::Sqlite(pool) => {
                let mut conn = pool.acquire().await?;
                let file: String =
                    sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
                        .fetch_one(&mut *conn)
                        .await?;
                if file.is_empty() {
                    return Err(Error::InvalidUrl);
                }
                let path = canonical_sqlite_path(Path::new(&file))?;
                let before = file_id(&path);
                let Some(rev) = Session::Sqlite(&mut conn).stamp().await? else {
                    return Ok(Location::Unstamped);
                };
                let after = file_id(&path);
                let Some(id) = before.filter(|b| after == Some(*b) && process_holds_file(*b))
                else {
                    return Ok(Location::Unverified);
                };
                Ok(Location::Known(sqlite_value(&path, &rev, Some(id))?))
            }
            Self::Postgres(pool) => {
                let mut conn = pool.acquire().await?;
                let (name, schema): (String, Option<String>) =
                    sqlx::query_as("SELECT current_database()::text, current_schema()::text")
                        .fetch_one(&mut *conn)
                        .await?;
                let Some(rev) = Session::Postgres(&mut conn).stamp().await? else {
                    return Ok(Location::Unstamped);
                };
                let Some(schema) = schema else {
                    return Ok(Location::Unverified);
                };
                Ok(Location::Known(postgres(
                    &pool.connect_options(),
                    &name,
                    Some(&schema),
                    &rev,
                )))
            }
        }
    }

    /// Publish only after the backup has opened and checked the archive.
    pub async fn record_backup_database(&self, root: &Path) -> Result<()> {
        let Location::Known(value) = self.location().await? else {
            return Err(Error::Open);
        };
        #[cfg(unix)]
        let readable = {
            use std::os::unix::fs::PermissionsExt;
            root.join(MARKER)
                .symlink_metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o777 == 0o644)
        };
        #[cfg(not(unix))]
        let readable = true;
        if readable && read(root).as_ref() == Some(&value) {
            return Ok(());
        }
        let bytes = marker_bytes(&value)?;
        let mut staged = tempfile::NamedTempFile::new_in(root).map_err(|_| Error::Open)?;
        staged.write_all(&bytes).map_err(|_| Error::Open)?;
        // The marker contains no credentials. A separately run viewer may
        // mount the archive read-only under another UID.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            staged
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))
                .map_err(|_| Error::Open)?;
        }
        staged.as_file().sync_all().map_err(|_| Error::Open)?;
        staged.persist(root.join(MARKER)).map_err(|_| Error::Open)?;
        Ok(())
    }

    /// `migrate` may run against another database than the running backup.
    /// Record this database only when the root has no marker yet, or when
    /// the marker names this database at another revision. Never replace the
    /// record of another database.
    pub async fn record_migrated_database(&self, root: &Path) -> Result<()> {
        if let Some(mut saved) = read(root) {
            let Location::Known(actual) = self.location().await? else {
                return Err(Error::Open);
            };
            saved["revision"] = actual["revision"].clone();
            if same(&saved, &actual) != Some(true) {
                return Ok(());
            }
        }
        self.record_backup_database(root).await
    }

    /// Whether this connection's database is the one the backup last recorded.
    /// For SQLite, the file identity is checked before and after reading the
    /// schema stamp and verified against the process's open file descriptors
    /// on Linux and macOS; an unverified or swapped path returns `Ok(None)`.
    pub async fn backup_database_matches(&self, root: &Path) -> Result<Option<bool>> {
        let Some(saved) = read(root) else {
            return Ok(None);
        };
        match self.location().await? {
            Location::Known(actual) => Ok(same(&saved, &actual)),
            Location::Unstamped => Ok(Some(false)),
            Location::Unverified => Ok(None),
        }
    }

    /// A configuration command only parses the target. Do not open a connection,
    /// initialize SQLite or create a missing path.
    pub fn configured_backup_matches(config: &ta_config::Config) -> Result<Option<bool>> {
        let Some(saved) = read(&config.backup_path) else {
            return Ok(None);
        };
        let url = archive_url(&config.database_path, |k| {
            config.database_option(k).map(str::to_owned)
        })?;
        let (scheme, rest) = url.split_once(':').ok_or(Error::InvalidUrl)?;
        let expected = if matches!(scheme, "sqlite" | "sqlite+aiosqlite") {
            let opts = crate::connect::sqlite_target(rest)
                .parse::<SqliteConnectOptions>()
                .map_err(|_| Error::InvalidUrl)?;
            // A memory database is not the file it names: nothing to compare.
            // Otherwise compare the file the live connection opens.
            let Some(file) = crate::connect::sqlite_file(&opts)? else {
                return Ok(None);
            };
            sqlite(&file, HEAD)?
        } else {
            let opts = crate::postgres_options(&url)?;
            let Some(name) = opts.get_database() else {
                return Ok(None);
            };
            postgres(&opts, name, None, HEAD)
        };
        Ok(same(&saved, &expected))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching_sqlite_paths_need_file_identity() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.db");
        fs::write(&file, b"first").unwrap();
        let original = sqlite(&file, HEAD).unwrap();
        let mut legacy = original.clone();
        legacy.as_object_mut().unwrap().remove("identity");
        assert_eq!(same(&legacy, &original), None);
        fs::rename(&file, dir.path().join("other")).unwrap();
        assert_eq!(same(&original, &sqlite(&file, HEAD).unwrap()), None);
        fs::write(&file, b"second").unwrap();
        let other = sqlite(&file, HEAD).unwrap();
        assert_eq!(
            same(&original, &other),
            if cfg!(any(unix, windows)) {
                Some(false)
            } else {
                None
            }
        );
        assert_eq!(
            same(&other, &other),
            if cfg!(any(unix, windows)) {
                Some(true)
            } else {
                None
            }
        );
        assert_eq!(same(&original, &sqlite(&file, "043").unwrap()), Some(false));
    }

    #[tokio::test]
    async fn copying_an_archive_changes_its_location_without_changing_its_marker() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.db");
        let copy = dir.path().join("copy.db");
        let db = Database::connect(&format!("sqlite:///{}", source.display()))
            .await
            .unwrap();
        db.migrate().await.unwrap();
        assert_eq!(db.backup_database_matches(dir.path()).await.unwrap(), None);
        db.record_backup_database(dir.path()).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let marker = dir.path().join(MARKER);
            assert_eq!(
                marker.metadata().unwrap().permissions().mode() & 0o777,
                0o644
            );
            fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
            db.record_backup_database(dir.path()).await.unwrap();
            assert_eq!(
                marker.metadata().unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        db.record_backup_database(dir.path()).await.unwrap();
        let empty = Database::connect(&format!(
            "sqlite:///{}",
            dir.path().join("empty.db").display()
        ))
        .await
        .unwrap();
        empty.initialize_viewer().await.unwrap();
        assert_eq!(
            empty.backup_database_matches(dir.path()).await.unwrap(),
            Some(false)
        );
        assert!(empty.record_backup_database(dir.path()).await.is_err());
        empty.close().await;
        assert_eq!(
            db.backup_database_matches(dir.path()).await.unwrap(),
            cfg!(any(unix, windows)).then_some(true)
        );
        db.close().await;
        std::fs::copy(source, &copy).unwrap();
        let second = Database::connect(&format!("sqlite:///{}", copy.display()))
            .await
            .unwrap();
        assert_eq!(
            second.backup_database_matches(dir.path()).await.unwrap(),
            Some(false)
        );
        assert_eq!(
            second.backup_database_matches(dir.path()).await.unwrap(),
            Some(false)
        );
        second.record_backup_database(dir.path()).await.unwrap();
        assert_eq!(
            second.backup_database_matches(dir.path()).await.unwrap(),
            cfg!(any(unix, windows)).then_some(true)
        );
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_migration_never_replaces_another_databases_record() {
        let dir = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            let url = format!("sqlite:///{}", dir.path().join(name).display());
            async move { Database::connect(&url).await.unwrap() }
        };
        let backup = open("backup.db").await;
        backup.migrate().await.unwrap();
        backup.record_backup_database(dir.path()).await.unwrap();
        let other = open("other.db").await;
        other.migrate().await.unwrap();
        other.record_migrated_database(dir.path()).await.unwrap();
        let root = dir.path();
        assert_eq!(
            backup.backup_database_matches(root).await.unwrap(),
            Some(true)
        );
        assert_eq!(
            other.backup_database_matches(root).await.unwrap(),
            Some(false)
        );
        // The same database at an older revision is updated.
        let mut stale = read(dir.path()).unwrap();
        stale["revision"] = "001".into();
        fs::write(dir.path().join(MARKER), stale.to_string()).unwrap();
        assert_eq!(
            backup.backup_database_matches(root).await.unwrap(),
            Some(false)
        );
        backup.record_migrated_database(dir.path()).await.unwrap();
        assert_eq!(
            backup.backup_database_matches(root).await.unwrap(),
            Some(true)
        );
        // Without a marker, a migration publishes one.
        fs::remove_file(dir.path().join(MARKER)).unwrap();
        other.record_migrated_database(dir.path()).await.unwrap();
        assert_eq!(
            other.backup_database_matches(root).await.unwrap(),
            Some(true)
        );
        backup.close().await;
        other.close().await;
    }

    #[test]
    fn offline_check_never_opens_the_target_or_publishes_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let url = "postgresql://synthetic:private@db.invalid:5432/demo";
        let opts = crate::postgres_options(url).unwrap();
        let identity = postgres(&opts, "demo", Some("public"), HEAD);
        assert!(!identity.to_string().contains("private"));
        assert!(!identity.to_string().contains("synthetic"));
        let cfg = |url: &str| {
            ta_config::Config::from_map([
                ("BACKUP_PATH", dir.path().to_str().unwrap()),
                ("DATABASE_URL", url),
            ])
            .unwrap()
        };
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            None
        );
        let file = dir.path().join(MARKER);
        fs::write(&file, "{}").unwrap();
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            None
        );
        fs::write(&file, identity.to_string()).unwrap();
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            Some(true)
        );
        assert_eq!(
            Database::configured_backup_matches(&cfg("postgresql://db.invalid/different")).unwrap(),
            Some(false)
        );
        assert_eq!(
            Database::configured_backup_matches(&cfg("sqlite:///unused.db")).unwrap(),
            Some(false)
        );
        assert_eq!(fs::read_to_string(file).unwrap(), identity.to_string());
    }

    #[test]
    fn a_marker_the_reader_would_refuse_is_never_written() {
        let marker = |host: &str| json!({"kind":"postgres","host":host,"port":5432,"database":"demo","revision":"044","hostaddr":"192.0.2.1"});
        assert!(marker_bytes(&marker(&"h".repeat(17000))).is_err());
        // Control: an ordinary host fits, and the reader takes back the bytes.
        let dir = tempfile::tempdir().unwrap();
        let ordinary = marker(&"h".repeat(128));
        fs::write(dir.path().join(MARKER), marker_bytes(&ordinary).unwrap()).unwrap();
        assert_eq!(read(dir.path()), Some(ordinary));
    }

    #[test]
    fn identity_tells_addresses_and_memory_targets_apart() {
        let id = |url: &str| {
            let opts = crate::postgres_options(url).unwrap();
            postgres(&opts, "demo", None, HEAD)
        };
        let base = "postgresql://synthetic:private@db.invalid:5432/demo";
        let first = id(&format!("{base}?hostaddr=192.0.2.1"));
        assert_ne!(first, id(&format!("{base}?hostaddr=192.0.2.2")));
        assert_ne!(first, id(base));
        assert!(!first.to_string().contains("private"));
        // Control: without hostaddr or schema the offline identity keeps its
        // earlier shape, so markers written before stay comparable.
        assert_eq!(
            id(base),
            json!({"kind":"postgres","host":"db.invalid","port":5432,"database":"demo","revision":HEAD})
        );
        // A role name with URL syntax in it must not break the lookup.
        let odd =
            id("postgresql://test%3Arole%2Fname:p%40ss@db.invalid:5432/demo?hostaddr=192.0.2.1");
        assert_eq!(odd["hostaddr"], "192.0.2.1");
        assert_eq!(odd["host"], "db.invalid");
        assert!(
            id("postgresql://test%3Arole%2Fname@db.invalid:5432/demo")
                .get("hostaddr")
                .is_none()
        );
        // A host with URL syntax in it must not break the lookup either.
        let host =
            id("postgresql://db.invalid/demo?host=bad%3Ahost&hostaddr=192.0.2.1&sslmode=disable");
        assert_eq!(host["host"], "bad:host");
        assert_eq!(host["hostaddr"], "192.0.2.1");
        // A Unix socket still decides the route when it is set.
        let socket = id("postgresql://synthetic@/demo?host=%2Ftmp%2Fpg&hostaddr=192.0.2.1");
        assert_eq!(socket["host"], "/tmp/pg");
        assert!(socket.get("hostaddr").is_none());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.db");
        fs::write(&file, b"archive").unwrap();
        fs::write(
            dir.path().join(MARKER),
            sqlite(&file, HEAD).unwrap().to_string(),
        )
        .unwrap();
        let cfg = |url: String| {
            ta_config::Config::from_map([
                ("BACKUP_PATH", dir.path().to_str().unwrap().to_owned()),
                ("DATABASE_URL", url),
            ])
            .unwrap()
        };
        let disk = format!("sqlite:///{}", file.display());
        assert_eq!(
            Database::configured_backup_matches(&cfg(disk.clone())).unwrap(),
            cfg!(any(unix, windows)).then_some(true)
        );
        for memory in ["?mode=memory", "?mode=memory&cache=private", "?vfs=memdb"] {
            assert_eq!(
                Database::configured_backup_matches(&cfg(format!("{disk}{memory}"))).unwrap(),
                None,
                "{memory}"
            );
        }
        // An encoded `:memory:` is the file the live connection opens in the
        // working folder, so it is compared: it is not this archive.
        assert_eq!(
            Database::configured_backup_matches(&cfg("sqlite:///%3Amemory%3A".into())).unwrap(),
            Some(false)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn swapped_sqlite_file_is_never_published_or_matched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let moved = dir.path().join("moved.db");
        let url = format!("sqlite:///{}", path.display());
        let db = Database::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!();
        };
        let wait_idle = || async {
            for _ in 0..100 {
                if pool.num_idle() > 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            panic!("pool did not return its connection to the idle queue");
        };
        // `migrate` closes its own connection on drop; warm the pool so it
        // holds an open descriptor to the original file before the swap.
        let _: i64 = sqlx::query_scalar("SELECT 1")
            .fetch_one(pool)
            .await
            .unwrap();
        wait_idle().await;
        // Move the open database aside and put a distinct file with the same
        // revision at the original path while `db` still holds the old file.
        fs::rename(&path, &moved).unwrap();
        fs::copy(&moved, &path).unwrap();
        // Publishing must refuse: the pool does not hold the replacement file.
        assert!(db.record_backup_database(dir.path()).await.is_err());
        wait_idle().await;
        assert!(db.record_migrated_database(dir.path()).await.is_err());
        wait_idle().await;
        assert!(!dir.path().join(MARKER).exists());
        // Even if a marker names the replacement file, the stale pool must not
        // report a match.
        fs::write(
            dir.path().join(MARKER),
            sqlite(&path, HEAD).unwrap().to_string(),
        )
        .unwrap();
        assert_eq!(db.backup_database_matches(dir.path()).await.unwrap(), None);
        db.close().await;
    }

    #[cfg(windows)]
    #[test]
    fn windows_sqlite_marker_records_volume_and_file_index() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.db");
        let other_path = dir.path().join("other.db");
        fs::write(&file, b"first").unwrap();
        fs::write(&other_path, b"other").unwrap();
        let first = sqlite(&file, HEAD).unwrap();
        assert!(first["identity"]["volume"].as_u64().is_some());
        assert!(first["identity"]["index"].as_u64().is_some());
        assert_eq!(same(&first, &first), Some(true));
        // Different path or revision still mismatches.
        assert_eq!(
            same(&first, &sqlite(&other_path, HEAD).unwrap()),
            Some(false)
        );
        assert_eq!(same(&first, &sqlite(&file, "043").unwrap()), Some(false));
        // Replacing the file at the same path changes its file index.
        fs::rename(&file, dir.path().join("moved.db")).unwrap();
        fs::write(&file, b"second").unwrap();
        let replaced = sqlite(&file, HEAD).unwrap();
        assert_eq!(same(&first, &replaced), Some(false));
        assert_eq!(same(&replaced, &replaced), Some(true));
    }

    #[test]
    fn windows_and_postgres_schema_identities_distinguish_targets() {
        let win_a = json!({"kind":"sqlite","file":"C:\\archive.db","revision":HEAD,"identity":{"volume":1,"index":10}});
        let win_b = json!({"kind":"sqlite","file":"C:\\archive.db","revision":HEAD,"identity":{"volume":1,"index":11}});
        let win_c = json!({"kind":"sqlite","file":"C:\\archive.db","revision":HEAD,"identity":{"volume":2,"index":10}});
        let unix_a = json!({"kind":"sqlite","file":"C:\\archive.db","revision":HEAD,"identity":{"device":1,"inode":10}});
        assert_eq!(same(&win_a, &win_a), Some(true));
        assert_eq!(same(&win_a, &win_b), Some(false));
        assert_eq!(same(&win_a, &win_c), Some(false));
        assert_eq!(same(&win_a, &unix_a), None);

        let pg_a = json!({"kind":"postgres","host":"db.invalid","port":5432,"database":"demo","schema":"alpha","revision":HEAD});
        let pg_b = json!({"kind":"postgres","host":"db.invalid","port":5432,"database":"demo","schema":"beta","revision":HEAD});
        let pg_offline = json!({"kind":"postgres","host":"db.invalid","port":5432,"database":"demo","revision":HEAD});
        assert_eq!(same(&pg_a, &pg_a), Some(true));
        assert_eq!(same(&pg_a, &pg_b), Some(false));
        // Offline config check has no schema and still confirms host/port/db/rev.
        assert_eq!(same(&pg_a, &pg_offline), Some(true));
        // Legacy marker without schema cannot confirm a live schema.
        assert_eq!(same(&pg_offline, &pg_a), None);

        // Non-string schema in a marker is rejected by the reader.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(MARKER),
            json!({"kind":"postgres","host":"db.invalid","port":5432,"database":"demo","schema":42,"revision":HEAD}).to_string(),
        )
        .unwrap();
        assert_eq!(read(dir.path()), None);
    }
}
