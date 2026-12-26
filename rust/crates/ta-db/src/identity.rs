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

/// The file behind an open Windows handle.
#[cfg(windows)]
fn handle_id(handle: *mut std::ffi::c_void) -> Option<FileId> {
    use std::ffi::c_void;
    use std::mem::MaybeUninit;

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

    // INVALID_HANDLE_VALUE is -1.
    if handle.is_null() || handle as isize == -1 {
        return None;
    }
    let mut info = MaybeUninit::<ByHandleFileInformation>::uninit();
    // SAFETY: the caller keeps `handle` open for the duration of the call, and
    // `info` points to aligned writable storage matching Win32
    // BY_HANDLE_FILE_INFORMATION.
    let ok = unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) };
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

/// The file the path names now. Only the offline check uses this: it has no
/// connection, so the path is all it can compare.
#[cfg(windows)]
fn file_id(path: &Path) -> Option<FileId> {
    use std::os::windows::io::AsRawHandle;
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    handle_id(file.as_raw_handle())
}

#[cfg(not(any(unix, windows)))]
fn file_id(_path: &Path) -> Option<FileId> {
    None
}

/// What SQLite's own handle says about the main database file.
enum Opened {
    /// The connection reads this file. `None` when the platform or the VFS
    /// cannot say which file it is.
    File(Option<FileId>),
    /// The path now names another file than the one the connection reads.
    /// Only unix compares the path: elsewhere the ID is the handle's own.
    #[cfg_attr(not(unix), expect(dead_code))]
    Replaced,
}

/// Ask the connection itself, never the path and never the process's other
/// descriptors: another connection may hold a different file.
async fn opened_file(conn: &mut sqlx::SqliteConnection, path: &Path) -> Result<Opened> {
    let mut handle = conn.lock_handle().await?;
    Ok(handle_file(handle.as_raw_handle().as_ptr(), path))
}

/// The name of the VFS the connection's main database uses.
#[cfg(unix)]
fn vfs_name(db: *mut libsqlite3_sys::sqlite3) -> Option<String> {
    use libsqlite3_sys::{SQLITE_FCNTL_VFSNAME, SQLITE_OK, sqlite3_file_control, sqlite3_free};
    let mut name: *mut std::ffi::c_char = std::ptr::null_mut();
    // SAFETY: `db` is a live connection this task holds locked for the call,
    // "main" is NUL-terminated, and SQLITE_FCNTL_VFSNAME writes one pointer
    // to a string from sqlite3_malloc, which the caller frees.
    let rc = unsafe {
        sqlite3_file_control(
            db,
            c"main".as_ptr(),
            SQLITE_FCNTL_VFSNAME,
            (&raw mut name).cast(),
        )
    };
    if name.is_null() {
        return None;
    }
    // SAFETY: SQLite returned a NUL-terminated string that stays valid until
    // it is freed below.
    let owned = unsafe { std::ffi::CStr::from_ptr(name) }
        .to_str()
        .ok()
        .map(str::to_owned);
    // SAFETY: the string came from sqlite3_malloc and is freed once.
    unsafe { sqlite3_free(name.cast()) };
    (rc == SQLITE_OK).then_some(owned).flatten()
}

/// SQLite's unix VFS answers SQLITE_FCNTL_HAS_MOVED by comparing the inode it
/// holds open with a fresh stat of its path. The path's (device, inode) read
/// before and after that answer is then the open file's. Only `unix` and
/// `unix-excl` keep that inode: `unix-dotfile` and `unix-none` answer "not
/// moved" for any file, so they cannot say which file is open.
#[cfg(unix)]
fn handle_file(db: *mut libsqlite3_sys::sqlite3, path: &Path) -> Opened {
    use libsqlite3_sys::{SQLITE_FCNTL_HAS_MOVED, SQLITE_OK, sqlite3_file_control};
    if !matches!(vfs_name(db).as_deref(), Some("unix" | "unix-excl")) {
        return Opened::File(None);
    }
    let before = file_id(path);
    let mut moved: std::ffi::c_int = 0;
    // SAFETY: `db` is a live connection this task holds locked for the call,
    // "main" is NUL-terminated, and SQLITE_FCNTL_HAS_MOVED writes one int.
    let rc = unsafe {
        sqlite3_file_control(
            db,
            c"main".as_ptr(),
            SQLITE_FCNTL_HAS_MOVED,
            (&raw mut moved).cast(),
        )
    };
    let after = file_id(path);
    if rc != SQLITE_OK {
        return Opened::File(None);
    }
    match before {
        Some(id) if moved == 0 && after == Some(id) => Opened::File(Some(id)),
        _ => Opened::Replaced,
    }
}

/// SQLITE_FCNTL_WIN32_GET_HANDLE returns the handle SQLite reads through, so
/// the file ID is the open file's, whatever the path resolves to now.
#[cfg(windows)]
fn handle_file(db: *mut libsqlite3_sys::sqlite3, _path: &Path) -> Opened {
    use libsqlite3_sys::{SQLITE_FCNTL_WIN32_GET_HANDLE, SQLITE_OK, sqlite3_file_control};
    let mut file: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `db` is a live connection this task holds locked for the call,
    // "main" is NUL-terminated, and SQLITE_FCNTL_WIN32_GET_HANDLE writes one
    // HANDLE. SQLite owns that handle; it stays open while the lock is held.
    let rc = unsafe {
        sqlite3_file_control(
            db,
            c"main".as_ptr(),
            SQLITE_FCNTL_WIN32_GET_HANDLE,
            (&raw mut file).cast(),
        )
    };
    if rc != SQLITE_OK {
        return Opened::File(None);
    }
    Opened::File(handle_id(file))
}

#[cfg(not(any(unix, windows)))]
fn handle_file(_db: *mut libsqlite3_sys::sqlite3, _path: &Path) -> Opened {
    Opened::File(None)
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
                // The offline check does not connect, so it cannot read the
                // schema, and a marker without one cannot confirm a schema.
                _ => None,
            }
        }
        _ => Some(saved == actual),
    }
}

/// The path agrees and only the file is new: a restored or copied archive, on
/// the same disk or another one. Only `migrate` may use this, because it opened
/// that file by the recorded path. For a viewer, another file at the same path
/// is what the warning is for.
fn same_place(saved: &Value, actual: &Value) -> bool {
    saved["file"] == actual["file"]
        && matches!(
            (FileId::from_json(saved), FileId::from_json(actual)),
            (Some(FileId::Unix { .. }), Some(FileId::Unix { .. }))
                | (Some(FileId::Windows { .. }), Some(FileId::Windows { .. }))
        )
}

/// What `saved` says about the database of `actual`, at any revision.
enum Named {
    /// Every field agrees, the file ID or the schema too. A SQLite file can
    /// also be a restored copy at the recorded path.
    Same,
    /// A marker written before markers had a file ID or a schema. Every
    /// field it has agrees, but the path or the database name alone cannot
    /// tell a replaced file or another schema apart, so it stays advisory.
    Legacy,
    Other,
}

fn names_database(saved: &Value, actual: &Value) -> Named {
    let mut saved = saved.clone();
    saved["revision"] = actual["revision"].clone();
    if same(&saved, actual) == Some(true) || saved["kind"] == "sqlite" && same_place(&saved, actual)
    {
        return Named::Same;
    }
    let mut current = actual.clone();
    match saved["kind"].as_str() {
        Some("sqlite") if FileId::from_json(&saved).is_none() => {
            saved["identity"] = Value::Null;
            current["identity"] = Value::Null;
        }
        Some("postgres") if saved.get("schema").is_none() => {
            if let Some(fields) = current.as_object_mut() {
                fields.remove("schema");
            }
        }
        _ => return Named::Other,
    }
    if saved == current {
        Named::Legacy
    } else {
        Named::Other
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

const STAGED_PREFIX: &str = ".telegram-archive-database.json.";
const STAGED_SUFFIX: &str = ".tmp";
const STAGED_RANDOM: usize = 20;

/// A killed process cannot run NamedTempFile's destructor. Remove the staged
/// markers that no writer holds locked. Where locking is unavailable, they are
/// left alone, and so is any file that `stage` could not have written.
fn collect_stale(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let staged = name
            .to_str()
            .and_then(|n| n.strip_prefix(STAGED_PREFIX))
            .and_then(|n| n.strip_suffix(STAGED_SUFFIX))
            .is_some_and(|n| {
                n.len() == STAGED_RANDOM && n.bytes().all(|b| b.is_ascii_alphanumeric())
            });
        // Does not follow a symbolic link.
        let small = || {
            entry
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= MARKER_LIMIT as u64)
        };
        if !staged || !small() {
            continue;
        }
        // Some network filesystems lock only a file open for writing.
        let opened = fs::File::options()
            .read(true)
            .write(true)
            .open(entry.path());
        if let Ok(file) = opened
            && file.try_lock().is_ok()
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// An empty staged marker, locked so that no other process collects it.
fn stage(root: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    loop {
        let staged = tempfile::Builder::new()
            .prefix(STAGED_PREFIX)
            .rand_bytes(STAGED_RANDOM)
            .suffix(STAGED_SUFFIX)
            .tempfile_in(root)?;
        // Another process can collect the file before it is locked.
        match staged.as_file().try_lock() {
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Ok(()) if !staged.path().try_exists()? => {}
            _ => return Ok(staged),
        }
    }
}

fn publish(root: &Path, value: &Value) -> Result<()> {
    collect_stale(root);
    #[cfg(unix)]
    let readable = {
        use std::os::unix::fs::PermissionsExt;
        root.join(MARKER)
            .symlink_metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o777 == 0o644)
    };
    #[cfg(not(unix))]
    let readable = true;
    if readable && read(root).as_ref() == Some(value) {
        return Ok(());
    }
    let bytes = marker_bytes(value)?;
    let mut staged = stage(root).map_err(|_| Error::Open)?;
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

/// Record a staged SQLite archive's identity into `dest_dir` before the file
/// is moved or hard-linked to `published_file`. The file ID is read from
/// `staged_db` (preserved across rename or hard-link) while the marker records
/// `published_file` as its final path.
pub fn record_staged_sqlite(
    staged_db: &Path,
    published_file: &Path,
    revision: &str,
    dest_dir: &Path,
) -> Result<()> {
    let path = canonical_sqlite_path(published_file)?;
    let id = file_id(staged_db);
    let value = sqlite_value(&path, revision, id)?;
    publish(dest_dir, &value)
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
                let Some(rev) = Session::Sqlite(&mut conn).stamp().await? else {
                    return Ok(Location::Unstamped);
                };
                // The revision and the file ID both come from this
                // connection's open file. A later swap of the path cannot
                // change either.
                match opened_file(&mut conn, &path).await? {
                    Opened::File(id) => Ok(Location::Known(sqlite_value(&path, &rev, id)?)),
                    Opened::Replaced => Ok(Location::Unverified),
                }
            }
            Self::Postgres(pool) => {
                // One snapshot for the stamp and its schema. Under READ
                // COMMITTED a migration that commits between the two reads
                // would pair the old revision with the schema.
                let mut tx = pool.begin().await?;
                sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                    .execute(&mut *tx)
                    .await?;
                let Some(rev) = Session::Postgres(&mut tx).stamp().await? else {
                    return Ok(Location::Unstamped);
                };
                // The schema of the alembic_version table the stamp was read
                // from, on the same connection and search path.
                let (name, schema): (String, Option<String>) = sqlx::query_as(
                    "SELECT current_database()::text, (SELECT n.nspname::text \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.oid = to_regclass('alembic_version'))",
                )
                .fetch_one(&mut *tx)
                .await?;
                tx.commit().await?;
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
        publish(root, &value)
    }

    /// `migrate` may run against another database than the running backup.
    /// Record this database only when the root has no marker yet, or when
    /// the marker names this database at another revision, or a SQLite file
    /// that a restored copy replaced at the same path. A marker without
    /// a file ID or a schema gets only the new revision: the next backup
    /// adds them, from the database it opened. Never replace the record of
    /// another database.
    pub async fn record_migrated_database(&self, root: &Path) -> Result<()> {
        let Location::Known(actual) = self.location().await? else {
            return Err(Error::Open);
        };
        match read(root) {
            None => publish(root, &actual),
            Some(saved) => match names_database(&saved, &actual) {
                Named::Same => publish(root, &actual),
                Named::Legacy => {
                    let mut updated = saved;
                    updated["revision"] = actual["revision"].clone();
                    publish(root, &updated)
                }
                Named::Other => Ok(()),
            },
        }
    }

    /// Whether this connection's database is the one the backup last recorded.
    /// For SQLite, the file ID is the one this connection's own handle reads.
    /// A connection whose file the path no longer names returns `Ok(None)`.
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
        Ok(Self::configured_backup(config)?.and_then(|(saved, expected)| same(&saved, &expected)))
    }

    /// The same check found a PostgreSQL record whose host, port, database and
    /// revision agree. Only its schema needs a connection to compare.
    pub fn configured_postgres_agrees(config: &ta_config::Config) -> bool {
        matches!(Self::configured_backup(config), Ok(Some((saved, expected)))
            if saved["kind"] == "postgres" && same(&saved, &expected).is_none())
    }

    /// The record of the backup and the one these settings would give.
    fn configured_backup(config: &ta_config::Config) -> Result<Option<(Value, Value)>> {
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
        Ok(Some((saved, expected)))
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

    #[test]
    fn a_killed_write_leaves_no_file_after_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let value = sqlite(&root.join("archive.db"), HEAD).unwrap();
        // What a killed process leaves: the file stays and its lock ends.
        let killed = || {
            let (file, path) = stage(root).unwrap().keep().unwrap();
            drop(file);
            path
        };
        let names = || {
            let mut names: Vec<_> = fs::read_dir(root)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };

        assert!(killed().exists());
        publish(root, &value).unwrap();
        assert_eq!(names(), [MARKER]);

        // Also when the marker is up to date and is not written again.
        assert!(killed().exists());
        publish(root, &value).unwrap();
        assert_eq!(names(), [MARKER]);

        // The file of a running writer stays.
        let running = stage(root).unwrap();
        publish(root, &value).unwrap();
        let staged = running.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(names(), [MARKER, staged]);
        running.persist(root.join(MARKER)).unwrap();
        assert_eq!(names(), [MARKER]);
    }

    #[test]
    fn only_staged_markers_are_collected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let token = "a".repeat(STAGED_RANDOM);
        let staged = format!("{STAGED_PREFIX}{token}{STAGED_SUFFIX}");
        let others = [
            ".tmpAbC123".to_owned(),
            format!("{STAGED_PREFIX}saved-copy{STAGED_SUFFIX}"),
            format!(
                "{STAGED_PREFIX}{}{STAGED_SUFFIX}",
                "-".repeat(STAGED_RANDOM)
            ),
            format!("{STAGED_PREFIX}{token}"),
        ];
        for name in others.iter().chain([&staged]) {
            fs::write(root.join(name), b"{}").unwrap();
        }
        collect_stale(root);
        for name in &others {
            assert!(root.join(name).exists(), "{name}");
        }
        assert!(!root.join(&staged).exists());

        // No marker is this large, whatever the name says.
        fs::write(root.join(&staged), vec![0; MARKER_LIMIT + 1]).unwrap();
        collect_stale(root);
        assert!(root.join(&staged).exists());
    }

    #[test]
    fn writers_at_the_same_time_do_not_collect_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..50 {
                        collect_stale(root);
                        let staged = stage(root).unwrap();
                        assert!(staged.path().exists());
                        collect_stale(root);
                        assert!(staged.path().exists());
                    }
                });
            }
        });
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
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

    /// A restored or copied archive has the same path and a new file.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_migration_adopts_a_restored_file_at_the_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("archive.db");
        let url = format!("sqlite:///{}", path.display());
        let db = Database::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        db.record_backup_database(root).await.unwrap();
        db.close().await;
        let recorded = read(root).unwrap();
        // The copy exists before the original goes, so its file ID is new.
        fs::copy(&path, root.join("copy.db")).unwrap();
        fs::remove_file(&path).unwrap();
        fs::rename(root.join("copy.db"), &path).unwrap();
        let db = Database::connect(&url).await.unwrap();
        let matches = async || db.backup_database_matches(root).await.unwrap();
        assert_eq!(matches().await, Some(false));
        db.record_migrated_database(root).await.unwrap();
        assert_eq!(matches().await, Some(true));
        assert_ne!(read(root).unwrap()["identity"], recorded["identity"]);
        let current = read(root).unwrap();
        let disk = if cfg!(windows) { "volume" } else { "device" };
        let other = |change: &str, value| {
            let mut other = current.clone();
            *other.pointer_mut(change).unwrap() = value;
            fs::write(root.join(MARKER), other.to_string()).unwrap();
            other
        };
        // A copy on another disk: the viewer's checks warn and leave the
        // marker alone, and only `migrate` records the file.
        let config = ta_config::Config::from_map([
            ("BACKUP_PATH", root.to_str().unwrap()),
            ("DATABASE_URL", &url),
        ])
        .unwrap();
        let offline = || Database::configured_backup_matches(&config).unwrap();
        let moved = other(&format!("/identity/{disk}"), json!(7));
        assert_eq!((matches().await, offline()), (Some(false), Some(false)));
        assert_eq!(read(root).unwrap(), moved);
        db.record_migrated_database(root).await.unwrap();
        assert_eq!(read(root).unwrap(), current);
        assert_eq!((matches().await, offline()), (Some(true), Some(true)));
        // Another path still is another database, on the same disk too.
        let elsewhere = other("/file", json!("/elsewhere/archive.db"));
        db.record_migrated_database(root).await.unwrap();
        assert_eq!(read(root).unwrap(), elsewhere);
        assert_eq!((matches().await, offline()), (Some(false), Some(false)));
        db.close().await;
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
        assert!(!Database::configured_postgres_agrees(&cfg(url)));
        fs::write(&file, "{}").unwrap();
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            None
        );
        assert!(!Database::configured_postgres_agrees(&cfg(url)));
        fs::write(&file, identity.to_string()).unwrap();
        // Without connecting there is no schema to compare: no answer, but
        // everything else agrees.
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            None
        );
        assert!(Database::configured_postgres_agrees(&cfg(url)));
        for other in [
            "postgresql://other.invalid:5432/demo",
            "postgresql://db.invalid:5433/demo",
            "postgresql://db.invalid:5432/different",
            "sqlite:///unused.db",
            "sqlite:///:memory:",
        ] {
            assert!(
                !Database::configured_postgres_agrees(&cfg(other)),
                "{other}"
            );
        }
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

    #[cfg(unix)]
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

    /// `unix-dotfile` and `unix-none` keep no inode, so SQLite answers "not
    /// moved" even after the path names another file. Their markers carry
    /// no file ID and never confirm a match, even for the replacement.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_vfs_without_a_moved_check_records_no_file_id() {
        for vfs in ["unix-dotfile", "unix-none"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("archive.db");
            let moved = dir.path().join("moved.db");
            let db = Database::connect(&format!("sqlite:///{}?vfs={vfs}", path.display()))
                .await
                .unwrap();
            db.migrate().await.unwrap();
            let Database::Sqlite(pool) = &db else {
                unreachable!();
            };
            let _: i64 = sqlx::query_scalar("SELECT 1")
                .fetch_one(pool)
                .await
                .unwrap();
            wait_idle(pool).await;
            fs::rename(&path, &moved).unwrap();
            fs::copy(&moved, &path).unwrap();
            db.record_backup_database(dir.path()).await.unwrap();
            let marker = read(dir.path()).unwrap();
            assert!(marker["identity"].is_null(), "{vfs}: {marker}");
            wait_idle(pool).await;
            assert_eq!(
                db.backup_database_matches(dir.path()).await.unwrap(),
                None,
                "{vfs}"
            );
            // Even a marker with the replacement's file ID confirms nothing.
            fs::write(
                dir.path().join(MARKER),
                sqlite(&path, HEAD).unwrap().to_string(),
            )
            .unwrap();
            wait_idle(pool).await;
            assert_eq!(
                db.backup_database_matches(dir.path()).await.unwrap(),
                None,
                "{vfs}"
            );
            db.close().await;
        }
    }

    /// Wait until the pool's connection is idle again, so the next call
    /// reuses the connection the pool already has.
    async fn wait_idle(pool: &sqlx::SqlitePool) {
        for _ in 0..100 {
            if pool.num_idle() > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("pool did not return its connection to the idle queue");
    }

    /// The pool's connection keeps the original file. A copy now sits at the
    /// path and this process holds the copy open, as a second connection
    /// would. The check must look at the connection that read the revision,
    /// not at whatever this process has open.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stale_connection_is_never_published_while_another_holds_the_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let moved = dir.path().join("moved.db");
        let db = Database::connect(&format!("sqlite:///{}", path.display()))
            .await
            .unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!();
        };
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(pool)
            .await
            .unwrap();
        wait_idle(pool).await;
        fs::rename(&path, &moved).unwrap();
        fs::copy(&moved, &path).unwrap();
        let _replacement = fs::File::open(&path).unwrap();
        assert!(db.record_backup_database(dir.path()).await.is_err());
        wait_idle(pool).await;
        assert!(!dir.path().join(MARKER).exists());
        fs::write(
            dir.path().join(MARKER),
            sqlite(&path, HEAD).unwrap().to_string(),
        )
        .unwrap();
        assert_eq!(db.backup_database_matches(dir.path()).await.unwrap(), None);
        db.close().await;
    }

    /// A marker written before file IDs existed (no `identity`, or `null` as
    /// native Windows wrote) names only a path, and the file there may have
    /// been replaced. `migrate` updates its revision and adds no file ID, so
    /// it stays unverified until a backup records the file it opened.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_migration_keeps_a_legacy_marker_of_the_same_path_advisory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("backup.db");
        let db = Database::connect(&format!("sqlite:///{}", path.display()))
            .await
            .unwrap();
        db.migrate().await.unwrap();
        db.record_backup_database(root).await.unwrap();
        let current = read(root).unwrap();
        assert!(!current["identity"].is_null());
        let mut null = current.clone();
        null["identity"] = Value::Null;
        let mut absent = current.clone();
        absent.as_object_mut().unwrap().remove("identity");
        for legacy in [null, absent] {
            let mut stale = legacy.clone();
            stale["revision"] = "001".into();
            fs::write(root.join(MARKER), stale.to_string()).unwrap();
            assert_eq!(db.backup_database_matches(root).await.unwrap(), Some(false));
            db.record_migrated_database(root).await.unwrap();
            assert_eq!(read(root), Some(legacy));
            assert_eq!(db.backup_database_matches(root).await.unwrap(), None);
            // The backup records the file it opened, and then it matches.
            db.record_backup_database(root).await.unwrap();
            assert_eq!(read(root).as_ref(), Some(&current));
            assert_eq!(db.backup_database_matches(root).await.unwrap(), Some(true));
        }
        // Control: a legacy marker of another file is never replaced.
        let mut other = current.clone();
        other["file"] = root.join("other.db").to_str().unwrap().into();
        other["identity"] = Value::Null;
        fs::write(root.join(MARKER), other.to_string()).unwrap();
        db.record_migrated_database(root).await.unwrap();
        assert_eq!(read(root), Some(other));
        db.close().await;
    }

    /// SQLite's own handle names the file it reads. Reopening the path would
    /// follow a junction that now points at another folder.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_identity_follows_the_open_handle_through_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let (a, b, link) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("link"),
        );
        for folder in [&root, &a, &b] {
            fs::create_dir(folder).unwrap();
        }
        let junction = |target: &Path| {
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(&link)
                .arg(target)
                .status()
                .unwrap();
            assert!(status.success());
        };
        junction(&a);
        let url = format!("sqlite:///{}", link.join("archive.db").display());
        let db = Database::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!();
        };
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(pool)
            .await
            .unwrap();
        db.record_backup_database(&root).await.unwrap();
        assert_eq!(db.backup_database_matches(&root).await.unwrap(), Some(true));
        wait_idle(pool).await;
        // `db` still holds the file in `a`. Point the junction at a copy in `b`.
        fs::copy(a.join("archive.db"), b.join("archive.db")).unwrap();
        fs::remove_dir(&link).unwrap();
        junction(&b);
        db.record_backup_database(&root).await.unwrap();
        let viewer = Database::connect(&url).await.unwrap();
        assert_eq!(
            viewer.backup_database_matches(&root).await.unwrap(),
            Some(false)
        );
        viewer.close().await;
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
        // The offline check has no schema, so it cannot confirm one.
        assert_eq!(same(&pg_a, &pg_offline), None);
        assert_eq!(same(&pg_offline, &pg_offline), None);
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
