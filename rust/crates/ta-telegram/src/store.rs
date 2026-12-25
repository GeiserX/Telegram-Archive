//! App-owned grammers storage using the same SQLite driver as ta-db.
use crate::Error;
use grammers_session::{
    BoxFuture, Session, SessionData,
    types::{
        ChannelKind, ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, PeerKind, UpdateState,
        UpdatesState,
    },
};
use sqlx::{ConnectOptions, Connection, Row, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{
    fs::{self, File, OpenOptions},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        RwLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Mutex;

const DATABASE: &str = "session.sqlite";
const MARKER: &str = "ta-telegram-sqlx-v1";
/// Every file a store can have. The database goes first, the marker last.
const FILES: [&str; 5] = [
    DATABASE,
    "session.sqlite-wal",
    "session.sqlite-shm",
    "session.sqlite-journal",
    MARKER,
];
/// The copy of the last logged-in session, beside it as in 9.x.
const COPY: &str = "session.sqlite.authenticated";
/// Where a session file that cannot be read goes when the copy replaces it.
const DAMAGED: &str = "session.sqlite.damaged";

pub(crate) async fn open(dir: &Path, fresh: bool) -> crate::Result<Store> {
    open_at(dir, fresh, dir).await
}

/// During import the login is tried in a temporary directory. Report the
/// permanent path so the operator can act on a single warning for that store.
pub(crate) async fn open_at(dir: &Path, fresh: bool, destination: &Path) -> crate::Result<Store> {
    let (store, new) = open_owned(dir, fresh, destination).await?;
    if let Some(new) = new {
        new.pending.store(true, Ordering::Relaxed);
    }
    Ok(store)
}

/// Create the store of a new login, which the returned guard owns.
pub(crate) async fn create(dir: &Path) -> crate::Result<(NewStore, Store)> {
    let (store, new) = open_owned(dir, true, dir).await?;
    Ok((new.ok_or(Error::Store)?, store))
}

/// A failure or a dropped call deletes the files of a new store.
async fn open_owned(
    dir: &Path,
    fresh: bool,
    destination: &Path,
) -> crate::Result<(Store, Option<NewStore>)> {
    let dir = dir.to_owned();
    let unusable = |cause| Error::StoreUnusable {
        path: destination.to_owned(),
        cause,
    };
    #[cfg(unix)]
    let destination = destination.to_owned();
    let (path, lock, new) = tokio::task::spawn_blocking(move || {
        let prepared = prepare(&dir, fresh)?;
        #[cfg(unix)]
        protect(&dir, &destination);
        Ok::<_, Error>(prepared)
    })
    .await
    .map_err(|_| Error::Store)?
    .map_err(|e| match e {
        Error::StoreUnusable { cause, .. } => unusable(cause),
        e => e,
    })?;
    let store = Store::connect(&path, lock, fresh)
        .await
        .map_err(|e| e.lock_failure().map_or(Error::Store, unusable))?;
    Ok((store, new))
}

/// [`open`] an existing store. When its session file is missing or damaged,
/// first put back the copy of the last login, if it belongs to `phone`.
pub(crate) async fn resume(dir: &Path, phone: &str) -> crate::Result<Store> {
    match open(dir, false).await {
        Err(e @ (Error::Store | Error::File(_))) => match restore(dir, phone).await {
            Ok(true) => open(dir, false).await,
            _ => Err(e),
        },
        opened => opened,
    }
}

async fn restore(dir: &Path, phone: &str) -> crate::Result<bool> {
    // Never while another process holds the store.
    let marker = dir.join(MARKER);
    let lock = OpenOptions::new().read(true).write(true).open(&marker)?;
    match try_lock(&lock) {
        Err(fs::TryLockError::Error(e)) if locking_unsupported(&e) => {}
        result => result.map_err(|_| Error::Store)?,
    }
    let _lock = Lease(lock);
    still_at(&_lock.0, &marker)?;
    let dir = fs::canonicalize(dir)?;
    let (db, copy) = (dir.join(DATABASE), dir.join(COPY));
    if !unusable(&db).await || !copy.symlink_metadata()?.is_file() {
        return Ok(false);
    }
    let mut saved = read_only(&copy).await.map_err(|_| Error::Store)?;
    let owner: sqlx::Result<String> =
        sqlx::query_scalar("SELECT login.phone FROM login, ta_session WHERE version = 1")
            .fetch_one(&mut saved)
            .await;
    let _ = saved.close().await;
    if !owner.is_ok_and(|owner| crate::account::matches_phone(phone, Some(&owner))) {
        return Ok(false);
    }
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    std::io::copy(&mut File::open(&copy)?, &mut file)?;
    file.as_file().sync_all()?;
    // A journal of the old file must never be replayed into the copy.
    for part in ["-journal", "-wal", "-shm", ""] {
        match fs::rename(
            dir.join(format!("{DATABASE}{part}")),
            dir.join(format!("{DAMAGED}{part}")),
        ) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    file.persist(&db).map_err(|e| e.error)?;
    ta_say::say!(
        Warn,
        "connection",
        "The session file {} was missing or damaged. Restored it from the copy of the last login.",
        db.display()
    );
    Ok(true)
}

async fn read_only(path: &Path) -> sqlx::Result<SqliteConnection> {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    options.disable_statement_logging().connect().await
}

/// True only for a session file that is gone or that SQLite calls damaged. A
/// missing permission, a busy file or a full disk says nothing about it.
async fn unusable(db: &Path) -> bool {
    match db.symlink_metadata() {
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        Ok(m) if !m.is_file() => return false,
        Ok(_) => {}
    }
    // Not read-only: SQLite must be able to finish an interrupted write first.
    let options = SqliteConnectOptions::new().filename(db);
    let read = async {
        let mut db = options.disable_statement_logging().connect().await?;
        let read = async {
            sqlx::query("SELECT version FROM ta_session")
                .fetch_optional(&mut db)
                .await?;
            sqlx::query_scalar::<_, String>("PRAGMA quick_check(1)")
                .fetch_one(&mut db)
                .await
        }
        .await;
        let _ = db.close().await;
        read
    };
    let e = match read.await {
        Err(sqlx::Error::Database(e)) => e,
        read => return read.is_ok_and(|found| found != "ok"),
    };
    let code = e.code().and_then(|c| c.parse::<i32>().ok()).unwrap_or(0) & 0xff;
    // SQLITE_CORRUPT, SQLITE_NOTADB, or an emptied file.
    matches!(code, 11 | 26) || code == 1 && e.message() == "no such table: ta_session"
}

#[cfg(unix)]
fn protect(dir: &Path, destination: &Path) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    fn set_mode(file: &File, mode: fs::Permissions) -> std::io::Result<()> {
        #[cfg(test)]
        if std::env::var_os("TA_TEST_IGNORE_STORE_CHMOD").is_some() {
            return Ok(());
        }
        file.set_permissions(mode)
    }

    // Check ownership and change mode on the same handle. Never follow a
    // replacement symlink or chmod a file linked outside the store.
    fn tighten(path: &Path, target: u32) -> std::io::Result<Option<u32>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        let expected = if target == 0o700 {
            metadata.is_dir()
        } else {
            metadata.is_file() && metadata.nlink() == 1
        };
        if !expected || metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let old = metadata.mode() & 0o7777;
        if old & 0o077 == 0 {
            return Ok(None);
        }
        set_mode(&file, fs::Permissions::from_mode(target))?;
        // Some mounts accept chmod but retain the mount-wide mode.
        if file.metadata()?.mode() & 0o777 != target {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(Some(old))
    }

    let mut changed = Vec::new();
    let mut warn = false;
    // SQLite creates these alongside the database and can remove them
    // between opens. Missing sidecars are normal. Check every existing
    // entry on its own handle, including when another entry failed.
    for (name, target, optional) in [
        ("", 0o700, false),
        (MARKER, 0o600, false),
        (DATABASE, 0o600, false),
        ("session.sqlite-wal", 0o600, true),
        ("session.sqlite-shm", 0o600, true),
        ("session.sqlite-journal", 0o600, true),
        (COPY, 0o600, true),
    ] {
        let entry = |root: &Path| {
            if name.is_empty() {
                root.to_owned()
            } else {
                root.join(name)
            }
        };
        match tighten(&entry(dir), target) {
            Ok(Some(old)) => changed.push(format!(
                "{} from {old:04o} to {target:04o}",
                entry(destination).display()
            )),
            Ok(None) => {}
            Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => warn = true,
        }
    }
    if !changed.is_empty() {
        ta_say::say!(
            Info,
            "session_lock",
            "Tightened session store {}.",
            changed.join(", ")
        );
    }
    if warn {
        static WARNED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
        let mut seen = WARNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !seen.iter().any(|path| path == destination) {
            seen.push(destination.to_owned());
            let path = destination.display();
            ta_say::say!(
                Warn,
                "session_lock",
                "Session store {path} holds the Telegram login key. Use chmod 700 on the directory and chmod 600 on its files, or mount exFAT/NTFS-3g with dmask=0077,fmask=0177 or SMB/CIFS with dir_mode=0700,file_mode=0600."
            );
        }
    }
}

fn prepare(dir: &Path, fresh: bool) -> crate::Result<(PathBuf, Lease, Option<NewStore>)> {
    let db = dir.join(DATABASE);
    let marker = dir.join(MARKER);
    let mut new = None;
    if fresh {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
        new = Some(NewStore {
            dir: dir.to_owned(),
            marker: None,
            db: None,
            pending: AtomicBool::new(false),
        });
    } else {
        // Only a missing directory means no login. A missing file inside
        // an existing store must still be reported as a file error.
        let directory = match dir.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::MissingStore),
            result => result?,
        };
        if !directory.is_dir() {
            return Err(Error::Store);
        }
        for file in [&marker, &db] {
            let metadata = file.symlink_metadata()?;
            if !metadata.is_file() {
                return Err(Error::Store);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 {
                    return Err(Error::Store);
                }
            }
        }
    }
    let mut files = OpenOptions::new();
    files.read(true).write(true).create_new(fresh);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        files.mode(0o600);
    }
    let mut lock = files.open(&marker)?;
    if let Some(new) = &mut new {
        // The guard owns the marker before anything else can fail.
        lock = new.marker.insert(lock).try_clone()?;
    }
    match try_lock(&lock) {
        Ok(()) => {}
        // Name the database itself: that is the file operators know.
        Err(fs::TryLockError::WouldBlock) => return Err(Error::StoreHeld(db)),
        // As 9.x does: run without the lock, and say so once per folder.
        Err(fs::TryLockError::Error(e)) if locking_unsupported(&e) => warn_unlocked(dir),
        Err(fs::TryLockError::Error(e)) => {
            return Err(Error::StoreUnusable {
                path: dir.to_owned(),
                cause: e.to_string(),
            });
        }
    }
    let lock = Lease(lock);
    still_at(&lock.0, &marker)?;
    if let Some(new) = &mut new {
        new.db = Some(files.open(&db)?.metadata()?);
    }
    // SQLite interprets relative names starting with "file:" as URIs.
    Ok((fs::canonicalize(dir)?.join(DATABASE), lock, new))
}

#[cfg(test)]
thread_local! {
    /// An OS error code `try_lock` returns instead of locking, on this thread.
    static LOCK_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

fn try_lock(file: &File) -> std::result::Result<(), fs::TryLockError> {
    #[cfg(test)]
    if let Some(code) = LOCK_ERROR.with(std::cell::Cell::get) {
        return Err(fs::TryLockError::Error(std::io::Error::from_raw_os_error(
            code,
        )));
    }
    file.try_lock()
}

/// Folders already reported as unable to lock, so each is reported once.
static UNLOCKED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn warn_unlocked(dir: &Path) {
    let mut seen = UNLOCKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !seen.iter().any(|d| d == dir) {
        seen.push(dir.to_owned());
        ta_say::say!(
            Warn,
            "session_lock",
            "The account folder {} cannot lock files, so nothing stops a second process from using this session. Make sure only one Telegram Archive process uses it.",
            dir.display()
        );
    }
}

/// The errors 9.x also treats as "this file system cannot lock": then it runs
/// without the lock. Any other error refuses. The Telethon import and the
/// store lock both use it.
pub(crate) fn locking_unsupported(e: &std::io::Error) -> bool {
    let Some(code) = e.raw_os_error() else {
        return false;
    };
    #[cfg(unix)]
    {
        [libc::ENOLCK, libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS].contains(&code)
    }
    // ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED.
    #[cfg(windows)]
    {
        code == 1 || code == 50
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = code;
        false
    }
}

// The store may have been moved away between the open and the lock. Only a
// lock on the marker still at its path guards the database at that path.
pub(crate) fn still_at(lock: &File, marker: &Path) -> crate::Result<()> {
    if unmoved(&lock.metadata()?, marker)? {
        Ok(())
    } else {
        Err(Error::Store)
    }
}

/// Whether `path` still names the file that `made` describes.
fn unmoved(made: &fs::Metadata, path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = path.symlink_metadata()?;
        Ok((made.dev(), made.ino()) == (now.dev(), now.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = (made, path);
        Ok(true)
    }
}

/// The folder a login has just created. Dropping it deletes the store files and
/// then the folder if it is empty, unless `pending` says that Telegram may have
/// accepted the login. If the marker or the database is not the file this login
/// made, everything stays.
pub(crate) struct NewStore {
    dir: PathBuf,
    /// None until the marker exists: then the folder is still empty.
    marker: Option<File>,
    /// No open handle: closing one would release the locks SQLite holds.
    db: Option<fs::Metadata>,
    pub(crate) pending: AtomicBool,
}

impl Drop for NewStore {
    fn drop(&mut self) {
        // Windows keeps the folder: SQLite still has its files open.
        if cfg!(not(unix)) || *self.pending.get_mut() {
            return;
        }
        let db = self.dir.join(DATABASE);
        let files = match (&self.marker, &self.db) {
            (None, _) => &[][..],
            (Some(marker), _) if still_at(marker, &self.dir.join(MARKER)).is_err() => return,
            (_, Some(made)) if unmoved(made, &db).unwrap_or(false) => &FILES[..],
            (_, None) if db.symlink_metadata().is_err() => &[MARKER],
            _ => return,
        };
        for file in files {
            match fs::remove_file(self.dir.join(file)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return,
                _ => {}
            }
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

// Keep diagnostics opaque even when grammers wraps the storage error.
#[derive(Debug, thiserror::Error)]
#[error("cannot access the account store")]
pub(crate) struct StoreError;

impl From<sqlx::Error> for StoreError {
    fn from(_: sqlx::Error) -> Self {
        Self
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// Why a store did not open.
#[derive(Debug)]
enum OpenError {
    Sqlite(sqlx::Error),
    Invalid,
}

impl From<sqlx::Error> for OpenError {
    fn from(e: sqlx::Error) -> Self {
        Self::Sqlite(e)
    }
}

impl From<StoreError> for OpenError {
    fn from(_: StoreError) -> Self {
        Self::Invalid
    }
}

impl OpenError {
    /// SQLite's words when it could not lock, read or write the file, as on a
    /// network share without working locks. None for a damaged or foreign file.
    fn lock_failure(&self) -> Option<String> {
        let Self::Sqlite(sqlx::Error::Database(e)) = self else {
            return None;
        };
        let code: i32 = e.code()?.parse().ok()?;
        // SQLITE_BUSY, SQLITE_LOCKED, SQLITE_IOERR, SQLITE_PROTOCOL, SQLITE_NOLFS.
        matches!(code & 0xff, 5 | 6 | 10 | 15 | 22)
            .then(|| format!("{} (SQLite error {code})", e.message()))
    }
}

// Release the lease before a caller can reopen the store. Relying on the
// final close can leave a lock alive while another descriptor still refers
// to the same open file description. Keep this field last in Store.
struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) struct Store {
    pub(super) db: Mutex<SqliteConnection>,
    defer_login: AtomicBool,
    /// Opened, not created: its key may be the only one of a login, also when
    /// no start has checked it yet, as after an import.
    existing: bool,
    /// This store refused to replace the key of its login.
    pub(crate) key_refused: AtomicBool,
    // Only DC lookups are synchronous. Keep the potentially large peer cache on disk.
    routing: RwLock<SessionData>,
    // Held until the last grammers handle (including the runner) releases the store.
    _lock: Lease,
}

impl Store {
    /// Resolve only an unambiguous route from the current account. Grammers
    /// refreshes these endpoints from help.getConfig as it connects.
    pub(crate) fn dc_for(&self, target: SocketAddr) -> Option<i32> {
        let data = self.routing.read().ok()?;
        let mut matches = data
            .dc_options
            .values()
            .filter(|dc| target == SocketAddr::V4(dc.ipv4) || target == SocketAddr::V6(dc.ipv6));
        let id = matches.next()?.id;
        matches.next().is_none().then_some(id)
    }

    /// Close the database, wait until SQLite has let go of its file, then
    /// release the lease. A dropped store closes its file later, on the
    /// driver's worker thread, and Windows refuses to delete or move a file
    /// that is still open.
    pub(crate) async fn close(self) -> Result<()> {
        let Self {
            db, _lock: lease, ..
        } = self;
        db.into_inner().close().await?;
        drop(lease);
        Ok(())
    }

    async fn connect(
        path: &Path,
        lock: Lease,
        fresh: bool,
    ) -> std::result::Result<Self, OpenError> {
        let mut db = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false)
            .disable_statement_logging()
            .connect()
            .await?;
        let mut data = SessionData::default();
        if fresh {
            let mut tx = db.begin().await?;
            sqlx::raw_sql(
                "CREATE TABLE ta_session (
                    version INTEGER PRIMARY KEY CHECK (version = 1),
                    home_dc INTEGER NOT NULL, pts INTEGER NOT NULL, qts INTEGER NOT NULL,
                    date INTEGER NOT NULL, seq INTEGER NOT NULL
                 );
                 CREATE TABLE dc (
                    id INTEGER PRIMARY KEY, ipv4 TEXT NOT NULL, ipv6 TEXT NOT NULL,
                    auth_key BLOB CHECK (length(auth_key) = 256)
                 );
                 CREATE TABLE peer (
                    dialog_id INTEGER PRIMARY KEY, hash INTEGER, bot INTEGER,
                    is_self INTEGER, kind INTEGER
                 );
                 CREATE UNIQUE INDEX self_user ON peer(is_self) WHERE is_self = 1;
                 CREATE TABLE channel (id INTEGER PRIMARY KEY, pts INTEGER NOT NULL);",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO ta_session VALUES (1, ?, 0, 0, 0, 0)")
                .bind(data.home_dc)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        } else {
            // Validate the existing store before touching any auxiliary table.
            data.home_dc = sqlx::query_scalar("SELECT home_dc FROM ta_session WHERE version = 1")
                .fetch_one(&mut db)
                .await?;
            for row in sqlx::query("SELECT id, ipv4, ipv6, auth_key FROM dc")
                .fetch_all(&mut db)
                .await?
            {
                let dc = DcOption {
                    id: row.try_get("id")?,
                    ipv4: row
                        .try_get::<&str, _>("ipv4")?
                        .parse()
                        .map_err(|_| StoreError)?,
                    ipv6: row
                        .try_get::<&str, _>("ipv6")?
                        .parse()
                        .map_err(|_| StoreError)?,
                    auth_key: row
                        .try_get::<Option<&[u8]>, _>("auth_key")?
                        .map(|bytes| bytes.try_into().map_err(|_| StoreError))
                        .transpose()?,
                };
                data.dc_options.insert(dc.id, dc);
            }
        }
        // Additive for existing v1 stores. A journal entry is a complete TL
        // envelope, with peer tables, and has a stable identity until ack.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS startup (
                id INTEGER PRIMARY KEY AUTOINCREMENT, envelope BLOB NOT NULL
             )",
        )
        .execute(&mut db)
        .await?;
        // A crash during channel seeding may strand a covered update in
        // memory. Keep a positive starting point so dialog seeding on resume
        // cannot overwrite it with a newer head. Existing channels are never
        // guarded. Consume the guard and rewind in the same transaction.
        sqlx::query("CREATE TABLE IF NOT EXISTS seed_guard (id INTEGER PRIMARY KEY)")
            .execute(&mut db)
            .await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS startup_guard (kind TEXT PRIMARY KEY)")
            .execute(&mut db)
            .await?;
        // Additive too: the names this account saw, by marked id.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS name (dialog_id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        )
        .execute(&mut db)
        .await?;
        let mut recovery = db.begin().await?;
        // Before the account had a position, nothing is known about its
        // channels. Rewind them once the next list names them. After a later
        // crash the heads of that list apply, as on a first start.
        sqlx::query(
            "UPDATE OR REPLACE startup_guard SET kind = 'interrupted' WHERE kind = 'discovering'
                     AND NOT EXISTS (SELECT 1 FROM ta_session WHERE pts > 0)",
        )
        .execute(&mut *recovery)
        .await?;
        // Zero would sample another head and skip the very updates we lost.
        // Use a positive difference cursor, even if GetState never returned.
        sqlx::query(
            "UPDATE ta_session SET pts = 1, qts = 0, date = 1, seq = 0
                     WHERE EXISTS (SELECT 1 FROM startup_guard WHERE kind = 'account')",
        )
        .execute(&mut *recovery)
        .await?;
        sqlx::query("DELETE FROM startup_guard WHERE kind = 'account'")
            .execute(&mut *recovery)
            .await?;
        sqlx::query("INSERT OR REPLACE INTO channel (id, pts) SELECT id, 1 FROM seed_guard")
            .execute(&mut *recovery)
            .await?;
        sqlx::query("DELETE FROM seed_guard")
            .execute(&mut *recovery)
            .await?;
        recovery.commit().await?;
        Ok(Self {
            db: Mutex::new(db),
            defer_login: AtomicBool::new(false),
            existing: !fresh,
            key_refused: AtomicBool::new(false),
            routing: RwLock::new(data),
            _lock: lock,
        })
    }

    /// Copy this logged-in store beside it. SQLite writes the copy, so it
    /// holds every committed change.
    pub(crate) async fn keep_copy(&self, dir: &Path, phone: &str) -> crate::Result<()> {
        let file = tempfile::NamedTempFile::new_in(dir)?;
        let path = file.path().to_str().ok_or(Error::Store)?;
        {
            let mut db = self.db.lock().await;
            for query in [
                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS login (id INTEGER PRIMARY KEY, phone TEXT NOT NULL)",
                ),
                sqlx::query("INSERT OR REPLACE INTO login VALUES (1, ?)").bind(phone),
                sqlx::query("VACUUM INTO ?").bind(path),
            ] {
                query.execute(&mut *db).await.map_err(|_| Error::Store)?;
            }
        }
        file.as_file().sync_all()?;
        file.persist(dir.join(COPY)).map_err(|e| e.error)?;
        Ok(())
    }

    pub(crate) async fn keep_names(&self, names: &[(i64, String)]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let mut db = self.db.lock().await;
        let mut tx = db.begin().await?;
        for (id, name) in names {
            sqlx::query(
                "INSERT INTO name (dialog_id, name) VALUES (?, ?)
                 ON CONFLICT(dialog_id) DO UPDATE SET name = excluded.name
                 WHERE name.name <> excluded.name",
            )
            .bind(*id)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn name(&self, id: i64) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT name FROM name WHERE dialog_id = ?")
                .bind(id)
                .fetch_optional(&mut *self.db.lock().await)
                .await?,
        )
    }

    pub(crate) fn defer_login_checkpoint(&self) {
        self.defer_login.store(true, Ordering::Release);
    }

    // Arm before the sender starts. A failed login, a cancelled GetState or
    // a full input queue can all precede the first checkpoint transaction.
    pub(crate) async fn begin_capture(&self, empty: bool) -> Result<()> {
        if self.defer_login.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut db = self.db.lock().await;
        let mut tx = db.begin().await?;
        if empty {
            sqlx::query("INSERT OR IGNORE INTO startup_guard VALUES ('account')")
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("INSERT OR IGNORE INTO startup_guard VALUES ('discovering')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if empty {
            self.defer_login_checkpoint();
        }
        Ok(())
    }

    pub(crate) async fn guard_channels(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut db = self.db.lock().await;
        let mut tx = db.begin().await?;
        let interrupted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM startup_guard WHERE kind = 'interrupted')",
        )
        .fetch_one(&mut *tx)
        .await?;
        for id in ids {
            if interrupted {
                sqlx::query("INSERT OR IGNORE INTO channel (id, pts) VALUES (?, 1)")
                    .bind(*id)
                    .execute(&mut *tx)
                    .await?;
            } else {
                sqlx::query("INSERT OR IGNORE INTO seed_guard (id) SELECT ? WHERE NOT EXISTS (SELECT 1 FROM channel WHERE id = ?)")
                    .bind(*id)
                    .bind(*id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        // Replace the discovery marker with per-channel protection in
        // one transaction, including when a cancelled caller never retries.
        sqlx::query("DELETE FROM startup_guard WHERE kind IN ('discovering', 'interrupted')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Updates were lost before the channel list, nobody knows of which
    /// channels. The next list rewinds each one without a position.
    pub(crate) async fn lost_updates(&self) -> Result<()> {
        sqlx::query(
            "UPDATE OR REPLACE startup_guard SET kind = 'interrupted' WHERE kind = 'discovering'",
        )
        .execute(&mut *self.db.lock().await)
        .await?;
        Ok(())
    }

    // Only retire heads the relay actually adopted. A failed seed can
    // leave additional guards which must still rewind on the next open.
    pub(crate) async fn finish_startup(
        &self,
        account: bool,
        ids: &[i64],
        complete: bool,
        starts: impl IntoIterator<Item = (i64, i32)>,
    ) -> Result<()> {
        let mut db = self.db.lock().await;
        let mut tx = db.begin().await?;
        // The first one of a channel stays.
        for (id, pts) in starts {
            sqlx::query("INSERT OR IGNORE INTO channel (id, pts) VALUES (?, ?)")
                .bind(id)
                .bind(pts)
                .execute(&mut *tx)
                .await?;
        }
        if complete {
            // No update for an unseen channel is left without a position.
            // Only a channel list can resolve an earlier interruption.
            sqlx::query("DELETE FROM startup_guard WHERE kind = 'discovering'")
                .execute(&mut *tx)
                .await?;
        }
        if account {
            sqlx::query("DELETE FROM startup_guard WHERE kind = 'account'")
                .execute(&mut *tx)
                .await?;
        }
        for id in ids {
            sqlx::query("DELETE FROM seed_guard WHERE id = ?")
                .bind(*id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn initialize(
        &self,
        state: &UpdatesState,
        envelopes: &[Vec<u8>],
    ) -> Result<()> {
        let mut db = self.db.lock().await;
        Self::checkpoint(&mut db, state, envelopes).await?;
        self.defer_login.store(false, Ordering::Release);
        Ok(())
    }

    async fn checkpoint(
        db: &mut SqliteConnection,
        state: &UpdatesState,
        envelopes: &[Vec<u8>],
    ) -> Result<()> {
        let mut tx = db.begin().await?;
        for bytes in envelopes {
            Self::enqueue(&mut tx, bytes).await?;
        }
        sqlx::query("UPDATE ta_session SET pts = ?, qts = ?, date = ?, seq = ?")
            .bind(state.pts)
            .bind(state.qts)
            .bind(state.date)
            .bind(state.seq)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM channel").execute(&mut *tx).await?;
        for channel in &state.channels {
            sqlx::query("INSERT INTO channel (id, pts) VALUES (?, ?)")
                .bind(channel.id)
                .bind(channel.pts)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn enqueue(db: &mut SqliteConnection, bytes: &[u8]) -> Result<()> {
        sqlx::query("INSERT INTO startup (envelope) VALUES (?)")
            .bind(bytes)
            .execute(db)
            .await?;
        Ok(())
    }

    // Temporary, connection-local spill storage for the original live feed.
    // Recovery relies only on the durable startup journal and checkpoints.
    pub(crate) async fn spill(&self, bytes: &[u8]) -> Result<i64> {
        let mut db = self.db.lock().await;
        sqlx::query("CREATE TEMP TABLE IF NOT EXISTS live_feed (id INTEGER PRIMARY KEY, envelope BLOB NOT NULL)")
            .execute(&mut *db).await?;
        Ok(
            sqlx::query("INSERT INTO temp.live_feed (envelope) VALUES (?)")
                .bind(bytes)
                .execute(&mut *db)
                .await?
                .last_insert_rowid(),
        )
    }

    pub(crate) async fn original(&self, id: i64) -> Result<Vec<u8>> {
        Ok(
            sqlx::query_scalar("SELECT envelope FROM temp.live_feed WHERE id = ?")
                .bind(id)
                .fetch_one(&mut *self.db.lock().await)
                .await?,
        )
    }

    pub(crate) async fn discard_original(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM temp.live_feed WHERE id = ?")
            .bind(id)
            .execute(&mut *self.db.lock().await)
            .await?;
        Ok(())
    }

    pub(crate) async fn enqueue_late(&self, bytes: &[u8]) -> Result<()> {
        let mut db = self.db.lock().await;
        Self::enqueue(&mut db, bytes).await
    }

    pub(crate) async fn pending(&self) -> Result<Option<(i64, Vec<u8>)>> {
        Ok(
            sqlx::query_as("SELECT id, envelope FROM startup ORDER BY id LIMIT 1")
                .fetch_optional(&mut *self.db.lock().await)
                .await?,
        )
    }

    pub(crate) async fn acknowledge(&self, id: i64) -> Result<()> {
        // Cancellation after SQLite committed the delete may retry the same id.
        sqlx::query("DELETE FROM startup WHERE id = ?")
            .bind(id)
            .execute(&mut *self.db.lock().await)
            .await?;
        Ok(())
    }
}

impl Session for Store {
    type Error = StoreError;

    fn home_dc_id(&self) -> Result<i32> {
        Ok(self.routing.read().map_err(|_| StoreError)?.home_dc)
    }

    fn set_home_dc_id(&self, id: i32) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            sqlx::query("UPDATE ta_session SET home_dc = ?")
                .bind(id)
                .execute(&mut *db)
                .await?;
            self.routing.write().map_err(|_| StoreError)?.home_dc = id;
            Ok(())
        })
    }

    fn dc_option(&self, id: i32) -> Result<Option<DcOption>> {
        Ok(self
            .routing
            .read()
            .map_err(|_| StoreError)?
            .dc_options
            .get(&id)
            .cloned())
    }

    fn set_dc_option(&self, option: &DcOption) -> BoxFuture<'_, Result<()>> {
        let dc = option.clone();
        Box::pin(async move {
            let mut db = self.db.lock().await;
            // After a transport error 404 grammers makes a new key, which is
            // not logged in. Keep the key of the login: this connection ends
            // and the next one tries that key again. A new login always
            // starts in a new store, so it can still replace its key.
            let replaced = {
                let data = self.routing.read().map_err(|_| StoreError)?;
                let saved = data.dc_options.get(&dc.id).and_then(|dc| dc.auth_key);
                data.home_dc == dc.id && saved.is_some() && saved != dc.auth_key
            };
            if replaced
                && (self.existing
                    || sqlx::query("SELECT 1 FROM peer WHERE is_self = 1")
                        .fetch_optional(&mut *db)
                        .await?
                        .is_some())
            {
                if !self.key_refused.swap(true, Ordering::AcqRel) {
                    ta_say::say!(
                        Warn,
                        "connection",
                        "Telegram did not accept the saved login key. The saved login is kept and tried again. If this message comes back at every start, log in again."
                    );
                }
                return Err(StoreError);
            }
            sqlx::query("INSERT OR REPLACE INTO dc (id, ipv4, ipv6, auth_key) VALUES (?, ?, ?, ?)")
                .bind(dc.id)
                .bind(dc.ipv4.to_string())
                .bind(dc.ipv6.to_string())
                .bind(dc.auth_key.as_ref().map(|key| key.as_slice()))
                .execute(&mut *db)
                .await?;
            self.routing
                .write()
                .map_err(|_| StoreError)?
                .dc_options
                .insert(dc.id, dc);
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>>> {
        Box::pin(async move {
            let query = match peer.bot_api_dialog_id() {
                Some(id) => sqlx::query("SELECT * FROM peer WHERE dialog_id = ?").bind(id),
                None => sqlx::query("SELECT * FROM peer WHERE is_self = 1"),
            };
            let Some(row) = query.fetch_optional(&mut *self.db.lock().await).await? else {
                return Ok(None);
            };
            let peer =
                PeerId::from_bot_api_dialog_id(row.try_get("dialog_id")?).ok_or(StoreError)?;
            let id = peer.bare_id().ok_or(StoreError)?;
            let auth = row
                .try_get::<Option<i64>, _>("hash")?
                .map(PeerAuth::from_hash);
            Ok(Some(match peer.kind() {
                PeerKind::User => PeerInfo::User {
                    id,
                    auth,
                    bot: row.try_get("bot")?,
                    is_self: row.try_get("is_self")?,
                },
                PeerKind::Chat => PeerInfo::Chat { id },
                PeerKind::Channel => PeerInfo::Channel {
                    id,
                    auth,
                    kind: match row.try_get::<Option<i32>, _>("kind")? {
                        None => None,
                        Some(1) => Some(ChannelKind::Broadcast),
                        Some(2) => Some(ChannelKind::Megagroup),
                        Some(3) => Some(ChannelKind::Gigagroup),
                        Some(4) => Some(ChannelKind::Community),
                        _ => return Err(StoreError),
                    },
                },
            }))
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<()>> {
        self.cache_peers(vec![peer])
    }

    fn cache_peers(&self, peers: Vec<PeerInfo>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let mut tx = db.begin().await?;
            for peer in peers {
                let (bot, is_self, kind) = match peer {
                    PeerInfo::User { bot, is_self, .. } => (bot, is_self, None),
                    PeerInfo::Chat { .. } => (None, None, None),
                    PeerInfo::Channel { kind, .. } => (None, None, kind),
                };
                // Match PeerInfo::extend_info even for repeated IDs in one batch.
                sqlx::query(
                    "INSERT INTO peer (dialog_id, hash, bot, is_self, kind) VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT(dialog_id) DO UPDATE SET
                        hash = coalesce(excluded.hash, peer.hash),
                        bot = coalesce(excluded.bot, peer.bot),
                        is_self = coalesce(excluded.is_self, peer.is_self),
                        kind = coalesce(excluded.kind, peer.kind)",
                )
                .bind(peer.id().bot_api_dialog_id().ok_or(StoreError)?)
                .bind(peer.auth().map(|auth| auth.hash()))
                .bind(bot)
                .bind(is_self)
                .bind(kind.map(|k| k as i32))
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let (pts, qts, date, seq) =
                sqlx::query_as("SELECT pts, qts, date, seq FROM ta_session")
                    .fetch_one(&mut *db)
                    .await?;
            // The active receiver uses the adopted heads. Guards are for
            // recovery on open, never a reason to reseed or rewind mid-run.
            let channels = sqlx::query_as("SELECT id, pts FROM channel ORDER BY id")
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .map(|(id, pts)| ChannelState { id, pts })
                .collect();
            Ok(UpdatesState {
                pts,
                qts,
                date,
                seq,
                channels,
            })
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            // check_password can call this before identity verification.
            // The verified account will read a fresh head and commit its inbox.
            if self.defer_login.load(Ordering::Acquire) {
                return Ok(());
            }
            match update {
                UpdateState::All(state) => {
                    Self::checkpoint(&mut db, &state, &[]).await?;
                }
                UpdateState::Primary { pts, date, seq } => {
                    sqlx::query("UPDATE ta_session SET pts = ?, date = ?, seq = ?")
                        .bind(pts)
                        .bind(date)
                        .bind(seq)
                        .execute(&mut *db)
                        .await?;
                }
                UpdateState::Secondary { qts } => {
                    sqlx::query("UPDATE ta_session SET qts = ?")
                        .bind(qts)
                        .execute(&mut *db)
                        .await?;
                }
                UpdateState::Channel { id, pts } => {
                    sqlx::query("INSERT OR REPLACE INTO channel (id, pts) VALUES (?, ?)")
                        .bind(id)
                        .bind(pts)
                        .execute(&mut *db)
                        .await?;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod lock_tests {
    use super::*;

    fn unlocked(dir: &Path) -> bool {
        UNLOCKED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|d| d == dir)
    }

    /// A new store that its login keeps, and its lock.
    fn prepare_kept(dir: &Path) -> Lease {
        let (_, lock, new) = prepare(dir, true).unwrap();
        new.unwrap().pending.store(true, Ordering::Relaxed);
        lock
    }

    /// A failure between the folder and the finished store frees the name.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_store_that_cannot_be_created_leaves_its_name_free() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("half");
        LOCK_ERROR.with(|e| e.set(Some(libc::EIO)));
        let failed = prepare(&dir, true);
        LOCK_ERROR.with(|e| e.set(None));
        assert!(failed.is_err());
        assert!(!dir.exists());
        // Dropped after the database file exists, before the store is ready.
        drop(prepare(&dir, true).unwrap());
        assert!(!dir.exists());
        drop(create(&dir).await.unwrap());
        assert!(!dir.exists());
        drop(open(&dir, true).await.unwrap());
        assert!(dir.join(DATABASE).exists());
    }

    /// The marker takes the last file descriptor, so its lock handle fails.
    #[cfg(unix)]
    #[test]
    fn a_store_without_a_free_descriptor_leaves_its_name_free() {
        use rustix::process::{Resource, getrlimit, setrlimit};
        const CHILD: &str = "TA_TEST_LAST_DESCRIPTOR";
        if std::env::var_os(CHILD).is_none() {
            let name = "store::lock_tests::a_store_without_a_free_descriptor_leaves_its_name_free";
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(child.status.success(), "{child:?}");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("full");
        let mut limit = getrlimit(Resource::Nofile);
        limit.current = Some(64);
        setrlimit(Resource::Nofile, limit).unwrap();
        let mut taken: Vec<_> = std::iter::from_fn(|| File::open("/dev/null").ok()).collect();
        taken.pop();
        let failed = prepare(&dir, true);
        drop(taken);
        let Err(Error::File(e)) = failed else {
            panic!("the store was created")
        };
        assert_eq!(e.raw_os_error(), Some(libc::EMFILE));
        assert!(!dir.exists());
    }

    /// A store that is restored while a login waits is not the login's own.
    #[cfg(unix)]
    #[test]
    fn a_stopped_login_keeps_a_database_it_did_not_make() {
        let root = tempfile::tempdir().unwrap();
        let restored = |dir: &Path| {
            fs::write(root.path().join("new"), "restored").unwrap();
            fs::rename(root.path().join("new"), dir.join(DATABASE)).unwrap();
            fs::write(dir.join(FILES[1]), "log").unwrap();
        };
        let kept = |dir: &Path| {
            assert_eq!(fs::read(dir.join(DATABASE)).unwrap(), b"restored");
            assert_eq!(fs::read(dir.join(FILES[1])).unwrap(), b"log");
            assert!(dir.join(MARKER).exists());
        };
        // Over the finished database.
        let dir = root.path().join("after");
        let made = prepare(&dir, true).unwrap();
        restored(&dir);
        drop(made);
        kept(&dir);
        // Before this login could create its own.
        let dir = root.path().join("before");
        let (_, _lock, new) = prepare(&dir, true).unwrap();
        let mut new = new.unwrap();
        new.db = None;
        restored(&dir);
        drop(new);
        kept(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_lock_opens_with_one_warning() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("nolock");
        drop(prepare_kept(&dir));
        assert!(!unlocked(&dir));
        LOCK_ERROR.with(|e| e.set(Some(libc::ENOLCK)));
        let opened = prepare(&dir, false);
        let again = prepare(&dir, false);
        LOCK_ERROR.with(|e| e.set(None));
        assert!(opened.is_ok(), "{:?}", opened.err());
        assert!(again.is_ok(), "{:?}", again.err());
        assert!(unlocked(&dir));
        assert_eq!(
            UNLOCKED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|d| **d == dir)
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn any_other_lock_error_still_refuses() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("denied");
        drop(prepare_kept(&dir));
        LOCK_ERROR.with(|e| e.set(Some(libc::EACCES)));
        let opened = prepare(&dir, false);
        LOCK_ERROR.with(|e| e.set(None));
        // The error names the folder and the system's words.
        let error = opened.err().unwrap();
        assert!(matches!(error, Error::StoreUnusable { .. }), "{error:?}");
        let error = error.to_string();
        let cause = std::io::Error::from_raw_os_error(libc::EACCES);
        for part in [&dir.display().to_string(), &cause.to_string(), "nobrl"] {
            assert!(error.contains(part), "{error}");
        }
        assert!(!unlocked(&dir));
    }

    /// [resume] takes the lock again at once, to put back a damaged session.
    /// The second handle is what a child holds between fork and exec.
    #[tokio::test]
    async fn a_store_that_does_not_open_leaves_no_lock_to_a_child_process() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("damaged");
        let (path, lock, _new) = prepare(&dir, true).unwrap();
        let _child = lock.0.try_clone().unwrap();
        fs::write(&path, b"no database").unwrap();
        assert!(Store::connect(&path, lock, false).await.is_err());
        assert!(prepare(&dir, false).is_ok());
    }

    /// Control: a lock another handle holds still refuses.
    #[test]
    fn a_held_lock_still_refuses() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("held");
        let held = prepare_kept(&dir);
        let opened = prepare(&dir, false);
        assert!(
            matches!(&opened, Err(Error::StoreHeld(db)) if db.ends_with(DATABASE)),
            "{:?}",
            opened.err()
        );
        drop(held);
        assert!(prepare(&dir, false).is_ok());
        assert!(!unlocked(&dir));
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn reopen_after_drop_does_not_wait_for_a_duplicated_descriptor() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("reopen");
        let store = open(&dir, true).await.unwrap();
        let duplicate = store._lock.0.try_clone().unwrap();
        assert!(open(&dir, false).await.is_err());
        drop(store);
        let reopened = open(&dir, false).await.unwrap();
        drop(duplicate);
        assert!(open(&dir, false).await.is_err());
        drop(reopened);
    }

    #[tokio::test]
    async fn password_head_is_deferred_and_failed_baseline_rolls_back_envelopes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("startup");
        let store = open(&dir, true).await.unwrap();
        store.defer_login_checkpoint();
        let head = UpdatesState {
            pts: 42,
            seq: 19,
            ..Default::default()
        };
        store
            .set_update_state(UpdateState::All(head.clone()))
            .await
            .unwrap();
        assert_eq!(store.updates_state().await.unwrap().pts, 0);
        let mut bad = head.clone();
        bad.channels = vec![ChannelState { id: 1, pts: 4 }; 2];
        assert!(store.initialize(&bad, &[vec![1]]).await.is_err());
        drop(store);
        let store = open(&dir, false).await.unwrap();
        assert_eq!(store.updates_state().await.unwrap().pts, 0);
        assert!(store.pending().await.unwrap().is_none());
        store.defer_login_checkpoint();
        store.initialize(&head, &[vec![1], vec![2]]).await.unwrap();
        store
            .set_update_state(UpdateState::Channel { id: 2, pts: 5 })
            .await
            .unwrap();
        assert_eq!(store.updates_state().await.unwrap().channels[0].pts, 5);
        let first = store.pending().await.unwrap().unwrap().0;
        store.acknowledge(first).await.unwrap();
        store.acknowledge(first).await.unwrap();
        drop(store);
        let store = open(&dir, false).await.unwrap();
        assert_eq!(store.pending().await.unwrap().unwrap().1, [2]);
    }
}
