//! One-way import of a Telethon (9.x) SQLite session into the native store.
//!
//! The Telethon file is never opened in place. Its bytes are copied into a
//! private staging directory next to the target, and only the copy is
//! opened. A 9.x that holds its session lock is refused, and as a
//! best-effort guard for an older 9.x, so is a file that shows signs of a
//! running 9.x. Neither is copied. The native store is built in that staging
//! directory and renamed into place once complete, so a crash leaves either
//! no store or a whole one. Rolling back to 9.x keeps using the old file.
use crate::{Error, Result, store, store::locking_unsupported};
use futures_util::TryStreamExt;
use grammers_session::{
    Session,
    types::{ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, PeerKind, UpdatesState},
};
use sqlx::{ConnectOptions, Connection, Row, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

/// What an import adopted. The key itself never leaves the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Imported {
    /// The home data center recorded by Telethon.
    pub dc_id: i32,
    /// MTProto `auth_key_id`: the low 64 bits of SHA-1 of the key, as
    /// Telethon's `AuthKey.key_id` and grammers' `AuthKey::key_id` derive it.
    pub auth_key_id: u64,
    /// Whether Telethon's saved update state was carried over. Without it
    /// the first resume takes a fresh baseline, as after a new login.
    pub update_state: bool,
}

/// The authorization recorded in one Telethon session file.
struct Telethon {
    dc_id: i32,
    address: IpAddr,
    port: u16,
    auth_key: Zeroizing<[u8; 256]>,
    state: Option<UpdatesState>,
    peers: Vec<PeerInfo>,
}

/// The native store for a configured session path. Telethon treats
/// `SESSION_NAME=work.session` like `work`, so its file would sit exactly at
/// the configured path. Drop that suffix so the store and the Telethon file
/// never share a path: `work.session` keeps its store at `work`, beside
/// `work.session`, the same as `SESSION_NAME=work`. A name that is only dots
/// before the suffix (`.session`, `..session`) has no such base, so its store
/// is `<name>.store`.
pub fn store_dir(session_path: &Path) -> PathBuf {
    let Some(name) = session_path.file_name().and_then(|name| name.to_str()) else {
        return session_path.to_owned();
    };
    match name.strip_suffix(".session") {
        Some(base) if base.chars().all(|c| c == '.') => {
            session_path.with_file_name(format!("{name}.store"))
        }
        Some(base) => session_path.with_file_name(base),
        None => session_path.to_owned(),
    }
}

/// The 9.x files for a configured session path, in the order 9.x itself
/// tries them. Telethon names the live file `<SESSION_NAME>.session` unless
/// the name already ends in `.session`. 9.x always appends
/// `.session.authenticated` (written after each verified connect) and
/// `.session.bak` (before each connect) to the configured name, and falls
/// back to them when the live file lost its key.
pub fn telethon_files(session_path: &Path) -> [PathBuf; 3] {
    let with = |suffix: &str| {
        let mut name = OsString::from(session_path.as_os_str());
        name.push(suffix);
        PathBuf::from(name)
    };
    let live = if store_dir(session_path) == session_path {
        with(".session")
    } else {
        session_path.to_owned()
    };
    [live, with(".session.authenticated"), with(".session.bak")]
}

/// Import on first start: when the store for the configured `session_path`
/// (see [`store_dir`]) does not exist yet and a 9.x Telethon session with an
/// authorization key sits next to it, build the native store from it. Returns `None` when a store already exists
/// or there is nothing to import, and `Error::Unauthorized` when every
/// Telethon file there is logged out. Safe to call on every start.
pub async fn import_if_missing(session_path: &Path) -> Result<Option<Imported>> {
    match stage_if_missing(session_path, std::future::pending()).await? {
        None => Ok(None),
        Some(staged) => match staged.publish() {
            Ok(imported) => Ok(Some(imported)),
            // Another process finished the same import first.
            Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        },
    }
}

fn at_candidate(path: &Path, error: Error) -> Error {
    Error::SessionCandidate {
        path: path.to_owned(),
        source: Box::new(error),
    }
}

/// [`import_if_missing`] up to, but not including, the publish: the store is
/// built in its private staging directory and nothing exists at its path
/// yet. The import and session locks stay held until the returned
/// [`Staged`] is published or dropped; a drop deletes the staged store.
/// `stop` ends only the wait for another import of the same session folder,
/// in this process or another v10 process, with `Error::Cancelled`.
pub(crate) async fn stage_if_missing(
    session_path: &Path,
    stop: impl Future<Output = ()>,
) -> Result<Option<Staged>> {
    let store_dir = &store_dir(session_path);
    if exists(store_dir)? {
        // A kill right after the publish leaves the staging folder behind.
        clean_staging(&parent_of(store_dir), &telethon_files(session_path));
        return Ok(None);
    }
    let files = telethon_files(session_path);
    let candidate_error = |path: &Path, error: Error| {
        if path == files[0] {
            error
        } else {
            at_candidate(path, error)
        }
    };
    // Probe in 9.x's order and stop at the first file present: a backup name
    // is looked at only when the files before it cannot be used, so a name
    // too long for the backup suffix never blocks the live file.
    let mut present = false;
    for file in &files {
        if exists(file).map_err(|e| candidate_error(file, e))? {
            present = true;
            break;
        }
    }
    if !present {
        return Ok(None);
    }
    // One lock for every candidate, taken before any is chosen and held
    // until the store is published or the import gives up: no 9.x can start
    // between the live file and its backups.
    let folder = lock_folder(&files[0])?;
    let mut stop = std::pin::pin!(stop);
    let one = tokio::select! {
        biased;
        one = import_lock(folder) => one,
        () = stop.as_mut() => return Err(Error::Cancelled),
    };
    let live = session_lock(&files[0], stop.as_mut()).await?;
    // A v10 start in another process may have published while this one
    // waited for the import lock.
    if exists(store_dir)? {
        return Ok(None);
    }
    let (mut damaged, mut keyless) = (None, false);
    for source in &files {
        if !exists(source).map_err(|e| candidate_error(source, e))? {
            continue;
        }
        #[cfg(test)]
        tests::BEFORE_CANDIDATE.with(|hook| hook.borrow().as_ref().map(|f| f(&files[0])));
        // 9.x only ever opens the live file, so it stays watched while a
        // backup is imported.
        match stage_watching(source, store_dir, &live).await {
            Ok(stage) => {
                return Ok(Some(Staged {
                    stage,
                    store_dir: store_dir.clone(),
                    live,
                    _one: one,
                }));
            }
            // Signs of a running 9.x are not damage: stop, never fall back
            // to an older backup while 9.x may still be running.
            Err(e @ (Error::SessionInUse(_) | Error::SessionCandidate { .. })) => return Err(e),
            // Mirror 9.x: an empty, damaged or logged-out file falls through
            // to its backups. Report the first damage if none can be used.
            Err(e @ Error::InvalidSession(_)) => {
                damaged.get_or_insert_with(|| candidate_error(source, e));
            }
            Err(Error::Unauthorized) => keyless = true,
            // Another process finished the same import first.
            Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(None);
            }
            Err(e @ Error::File(_)) => return Err(candidate_error(source, e)),
            Err(e) => return Err(e),
        }
    }
    match (damaged, keyless) {
        (Some(e), _) => Err(e),
        // Only logged-out files: the account needs a new login.
        (None, true) => Err(Error::Unauthorized),
        (None, false) => Ok(None),
    }
}

/// Why an import stops instead of trying the 9.x backups. The lock is the
/// exact guard against a 9.x that takes it. The other checks are best effort for
/// an older 9.x: stopping 9.x before the first start is what makes an import
/// safe.
const LOCK_HELD: &str = "Another Telegram Archive process is using the session folder. \
    9.x holds .tg-archive.lock in the session folder. Stop 9.x, then try again. \
    With Docker Compose, run docker compose stop telegram-backup";
/// 9.x would follow the link to the folder it names; that folder is unknown
/// here, so its lock cannot be checked.
const DANGLING: &str = "Telethon session: it is a symbolic link to a file that does not exist, \
    so the folder 9.x locks is unknown. Fix or remove the link, then try again";
const WAL_PRESENT: &str = "Telethon session may be in use: a -wal file is present next to it, so 9.x may \
    still have it open. Stop 9.x. If 9.x is already stopped, start and stop it once so SQLite \
    can check the log in, then try again";
const JOURNAL_PRESENT: &str = "Telethon session may be in use: a non-empty -journal file is present next to it. \
    If 9.x is running, stop it. Then start and stop 9.x once so SQLite can roll back the journal. \
    Retry the import";
const CHANGED: &str = "Telethon session may be in use: it changed during the import, so 9.x may still be \
    running. Stop 9.x. If 9.x is already stopped, start and stop it once so SQLite can check \
    the log in, then try again";

/// The lock file a 9.x that knows it (9.x PR #716 and later) holds in the
/// folder of its session for as long as it runs.
const LOCK_FILE: &str = ".tg-archive.lock";
/// The lock v10 first starts queue on, in the same folder, before they take
/// [`LOCK_FILE`]. 9.x never takes it, so a start in another v10 process waits
/// here, with no deadline, until the other start has published or given up,
/// however long its login check takes. Only then is `LOCK_FILE` tried, once:
/// whoever holds it then is a running 9.x.
const IMPORT_LOCK_FILE: &str = ".tg-archive.import.lock";
/// How often a start polls for [`IMPORT_LOCK_FILE`] that another process holds.
const IMPORT_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// One import at a time per folder 9.x locks, in this process: a second
/// handle on the same lock file would find it held and refuse as if 9.x were
/// running. Other processes queue on [`IMPORT_LOCK_FILE`]. Sessions in other
/// folders import side by side, so a slow identity check of one account never
/// holds up another.
static IMPORTS: std::sync::Mutex<BTreeMap<PathBuf, Weak<tokio::sync::Mutex<()>>>> =
    std::sync::Mutex::new(BTreeMap::new());

/// The folder whose `.tg-archive.lock` 9.x takes for `session`.
fn lock_folder(session: &Path) -> Result<PathBuf> {
    let real = resolve_live(session)?;
    Ok(real.parent().unwrap_or(&real).to_owned())
}

async fn import_lock(folder: PathBuf) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut locks = IMPORTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        match locks.get(&folder).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(folder, Arc::downgrade(&lock));
                lock
            }
        }
    };
    match lock.clone().try_lock_owned() {
        Ok(one) => one,
        Err(_) => {
            #[cfg(test)]
            LOCK_WAIT.with(|wait| {
                if let Some(wait) = wait.borrow().as_ref() {
                    wait.notify_one();
                }
            });
            lock.lock_owned().await
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Notified when a start begins to wait for an import lock another
    /// start holds.
    pub(crate) static LOCK_WAIT: std::cell::RefCell<Option<std::sync::Arc<tokio::sync::Notify>>> =
        const { std::cell::RefCell::new(None) };
}

/// Closing one descriptor does not release a flock while a child still
/// has a duplicate between fork and exec. Unlock even on early returns.
struct Lock(fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The account's live Telethon file while the import holds its lock.
struct Live {
    /// The configured path, kept to check before publishing that it still
    /// resolves to `real`.
    given: PathBuf,
    /// The real file, resolved once when the lock was taken, as 9.x does.
    real: PathBuf,
    /// The file and its SQLite sidecars as seen right after the lock was taken.
    seen: SessionStamps,
    /// Kept open for the whole import; `None` where locking is unsupported.
    /// Declared before `_import`, so it is released first: the next v10
    /// start in the queue must find it free.
    _lock: Option<Lock>,
    /// This start's place at the head of the [`IMPORT_LOCK_FILE`] queue.
    _import: Option<Lock>,
}

/// The real path of the live file `session`: the real file, or, while it is
/// missing, its name in the real folder. Its folder is the one 9.x locks
/// (`dirname(realpath(file))`).
fn resolve_live(session: &Path) -> Result<PathBuf> {
    match fs::canonicalize(session) {
        Ok(real) => Ok(real),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if session
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                return Err(Error::InvalidSession(DANGLING));
            }
            let folder = match session.parent() {
                Some(p) if !p.as_os_str().is_empty() => fs::canonicalize(p)?,
                _ => fs::canonicalize(".")?,
            };
            Ok(folder.join(session.file_name().unwrap_or_default()))
        }
        Err(e) => Err(e.into()),
    }
}

/// Take the lock 9.x holds while it runs: `.tg-archive.lock` in the folder
/// 9.x locks for `session`, the real folder of the real file. First wait,
/// until `stop`, for a v10 start in another process to finish with the
/// folder (see [`IMPORT_LOCK_FILE`]). The returned
/// [`Live`] keeps both locks for the whole import, so a 9.x that starts
/// meanwhile refuses to run. Where the file system cannot lock files, 9.x
/// runs without the lock, and so does the import. An older 9.x takes no
/// lock, so the best-effort checks run in every case.
async fn session_lock(session: &Path, stop: impl Future<Output = ()>) -> Result<Live> {
    let real = resolve_live(session)?;
    let folder = real.parent().unwrap_or(&real);
    let import = wait_lock(lock_file(folder, IMPORT_LOCK_FILE)?, stop).await?;
    let file = lock_file(folder, LOCK_FILE)?;
    let lock = match file.try_lock() {
        Ok(()) => Some(Lock(file)),
        Err(fs::TryLockError::WouldBlock) => return Err(Error::SessionInUse(LOCK_HELD)),
        Err(fs::TryLockError::Error(e)) if locking_unsupported(&e) => {
            ta_say::err!(
                "The session folder cannot lock files, so only best-effort checks can tell whether 9.x is running. Make sure 9.x is stopped."
            );
            None
        }
        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
    };
    // Seen only with the lock held: every candidate must find the live file
    // as it was here, so a write or a restore between candidates stops the
    // import instead of passing unseen.
    let seen = session_stamps(&real)?;
    Ok(Live {
        given: session.to_owned(),
        real,
        seen,
        _lock: lock,
        _import: import,
    })
}

fn lock_file(folder: &Path, name: &str) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    // Never truncate or delete it: another process may hold it, and its
    // existence means nothing.
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(folder.join(name))?)
}

/// Lock `file`, waiting while another process holds it, until `stop`. `None`
/// where the file system cannot lock files: [`session_lock`] says so once
/// for `LOCK_FILE`.
async fn wait_lock(file: fs::File, stop: impl Future<Output = ()>) -> Result<Option<Lock>> {
    let mut stop = std::pin::pin!(stop);
    let mut announced = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(Lock(file))),
            Err(fs::TryLockError::WouldBlock) => {
                if !announced {
                    ta_say::err!(
                        "Waiting for another Telegram Archive start to finish importing the session ({IMPORT_LOCK_FILE})…"
                    );
                    announced = true;
                }
                tokio::select! {
                    biased;
                    () = stop.as_mut() => return Err(Error::Cancelled),
                    () = tokio::time::sleep(IMPORT_LOCK_POLL) => {}
                }
            }
            Err(fs::TryLockError::Error(e)) if locking_unsupported(&e) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

/// Build a new native store for the configured `session_path` (at
/// [`store_dir`]) from the Telethon file `source`, which may sit anywhere.
/// The lock and sidecar checks cover the account's live Telethon file as
/// well as `source`, because that is the file 9.x opens. Refuses an existing
/// store with `ErrorKind::AlreadyExists`, and a file without an
/// authorization key with `Error::Unauthorized`. `source` is only read,
/// never opened for writing.
pub async fn import(source: &Path, session_path: &Path) -> Result<Imported> {
    let store_dir = &store_dir(session_path);
    // An existing store is the answer whether or not 9.x runs, so report it
    // before the lock can refuse. The check after the lock stays.
    if exists(store_dir)? {
        return Err(already_exists());
    }
    let session = &telethon_files(session_path)[0];
    let live_error = |error| {
        if session == source || matches!(error, Error::SessionInUse(LOCK_HELD)) {
            error
        } else {
            at_candidate(session, error)
        }
    };
    let _one = import_lock(lock_folder(session).map_err(live_error)?).await;
    let live = session_lock(session, std::future::pending())
        .await
        .map_err(live_error)?;
    import_watching(source, store_dir, &live).await
}

/// Build the store from `source`, also watching `live`, the file 9.x would
/// open. `live` holds the session lock until this returns.
async fn import_watching(source: &Path, store_dir: &Path, live: &Live) -> Result<Imported> {
    let stage = stage_watching(source, store_dir, live).await?;
    stage.publish(store_dir, live)
}

/// A store built in private staging, not yet at its path.
struct Stage {
    /// Tells [`clean_staging`] that `holder` is in use. Released first.
    _in_use: Option<Lock>,
    holder: tempfile::TempDir,
    parent: PathBuf,
    /// For the test hook before the publish.
    #[cfg(test)]
    source: PathBuf,
    watched: Watched,
    copied: Stamps,
    imported: Imported,
}

/// A staged import that still holds the import and session locks. Publish it
/// once its login is verified; drop it to delete the staged store.
pub(crate) struct Staged {
    stage: Stage,
    store_dir: PathBuf,
    live: Live,
    _one: tokio::sync::OwnedMutexGuard<()>,
}

impl Staged {
    /// The staged store, to open and check before it is published.
    pub(crate) fn path(&self) -> PathBuf {
        self.stage.holder.path().join("store")
    }

    /// Rename the staged store into place. Refuses with
    /// `ErrorKind::AlreadyExists` when another start published first.
    pub(crate) fn publish(self) -> Result<Imported> {
        self.stage.publish(&self.store_dir, &self.live)
    }
}

/// Build the store from `source` in private staging, also watching `live`.
async fn stage_watching(source: &Path, store_dir: &Path, live: &Live) -> Result<Stage> {
    if exists(store_dir)? {
        return Err(already_exists());
    }
    let parent = parent_of(store_dir);
    clean_staging(&parent, &[source.to_owned(), live.real.clone()]);
    // Private staging on the same file system, so the final rename is atomic
    // and the copied key never lands in a shared temporary directory.
    let holder = staging(&parent)?;
    // Before any key is copied, so a folder with a key and no lock is a leftover.
    let in_use = lock_file(holder.path(), STAGING_LOCK)?;
    let in_use = wait_lock(in_use, std::future::pending()).await?;
    if let Some(lock) = &in_use {
        let name = holder.path().file_name().unwrap_or_default();
        std::io::Write::write_all(&mut &lock.0, name.as_encoded_bytes())?;
    }
    let source = real_path(source);
    let watched = Watched::new(&source, &live.real);
    let (session, copied) = read(&source, &watched, holder.path()).await?;
    // The live file must still be as the lock found it. A change means a
    // 9.x older than the lock wrote or restored it; a 9.x that takes the
    // lock cannot. The live file is the last watched path.
    if copied.last() != Some(&live.seen) {
        return Err(watched.error(&live.real, Error::SessionInUse(CHANGED)));
    }
    let imported = write(&session, &holder.path().join("store"), store_dir).await?;
    Ok(Stage {
        _in_use: in_use,
        holder,
        parent,
        #[cfg(test)]
        source,
        watched,
        copied,
        imported,
    })
}

impl Stage {
    fn publish(self, store_dir: &Path, live: &Live) -> Result<Imported> {
        #[cfg(test)]
        tests::BEFORE_PUBLISH.with(|hook| hook.borrow().as_ref().map(|f| f(&self.source)));
        // 9.x resolves the folder it locks once, when it starts. If the live
        // path now resolves elsewhere, a 9.x starting now locks another folder.
        let current = resolve_live(&live.given).map_err(|e| self.watched.error(&live.given, e))?;
        if current != live.real {
            return Err(self
                .watched
                .error(&live.given, Error::SessionInUse(CHANGED)));
        }
        // A last look before the rename, for a 9.x that started meanwhile.
        // Metadata cannot prove that no process holds the file: this narrows
        // the window, it does not close it.
        self.watched.no_wal()?;
        if let Some(path) = self.watched.changed(&self.copied)? {
            return Err(self.watched.error(path, Error::SessionInUse(CHANGED)));
        }
        publish(&self.holder.path().join("store"), store_dir, &self.parent)?;
        Ok(self.imported)
    }
}

fn parent_of(store_dir: &Path) -> PathBuf {
    match store_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
        _ => PathBuf::from("."),
    }
}

const STAGING: &str = ".ta-telethon-import-";
const STAGING_LOCK: &str = "in-use.lock";

/// Delete the staging folders that killed imports left in `parent`: each can
/// hold a copy of a login key. The import locks do not cover them all, because
/// they belong to the folder of the Telethon file, which can be a link. So an
/// import locks its own staging folder, and only an unlocked one goes. Where
/// files cannot be locked, nothing is deleted. `keep` are files in use.
fn clean_staging(parent: &Path, keep: &[PathBuf]) {
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let folder = entry.path();
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(STAGING.as_bytes())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let Some(lock) = own_leftover(&folder, keep) else {
            continue;
        };
        if let Err(e) = remove_leftover(&folder, lock)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            ta_say::err!(
                "WARNING: Could not delete {}, left by an interrupted import: {e}. It can hold a copy of the login key. Delete it by hand.",
                folder.display()
            );
        }
    }
}

const STAGED_COPY: [&str; 4] = [
    "telethon.sqlite",
    "telethon.sqlite-wal",
    "telethon.sqlite-shm",
    "telethon.sqlite-journal",
];

/// The lock of a folder that an import made: its lock file names the folder,
/// so a copied or renamed one does not count. Nothing is created to find out,
/// and one unknown entry keeps the folder.
fn own_leftover(folder: &Path, keep: &[PathBuf]) -> Option<fs::File> {
    let only = |dir: &Path, files: &[&str]| {
        fs::read_dir(dir).ok()?.try_for_each(|entry| {
            let entry = entry.ok()?;
            let (name, kind) = (entry.file_name(), entry.file_type().ok()?);
            let store = dir == folder && name == "store" && kind.is_dir();
            (store || kind.is_file() && files.iter().any(|file| name == *file)).then_some(())
        })
    };
    only(folder, &[&STAGED_COPY[..], &[STAGING_LOCK]].concat())?;
    if exists(&folder.join("store")).ok()? {
        only(&folder.join("store"), &crate::store::FILES)?;
    }
    let real = fs::canonicalize(folder).ok()?;
    if keep.iter().any(|file| real_path(file).starts_with(&real)) {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    let lock = options
        .read(true)
        .write(true)
        .open(folder.join(STAGING_LOCK))
        .ok()?;
    lock.try_lock().ok()?;
    let mut owner = String::new();
    std::io::Read::read_to_string(&mut &lock, &mut owner).ok()?;
    (folder.file_name()? == owner.as_str()).then_some(lock)
}

/// Delete file by file, never a tree: what appears meanwhile stays.
fn remove_leftover(folder: &Path, lock: fs::File) -> std::io::Result<()> {
    use crate::store::{FILES, remove_files};
    let store = folder.join("store");
    if store.exists() {
        remove_files(&store, &FILES)?;
        fs::remove_dir(&store)?;
    }
    remove_files(folder, &STAGED_COPY)?;
    // Windows deletes a folder only once its files are closed.
    drop(lock);
    remove_files(folder, &[STAGING_LOCK])?;
    fs::remove_dir(folder)
}

fn staging(parent: &Path) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(STAGING);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir_in(parent)?)
}

fn exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn already_exists() -> Error {
    Error::File(std::io::ErrorKind::AlreadyExists.into())
}

fn invalid() -> Error {
    Error::InvalidSession("The file is damaged or is not a Telethon session")
}

async fn read(source: &Path, watched: &Watched, scratch: &Path) -> Result<(Telethon, Stamps)> {
    let metadata = fs::metadata(source)?;
    if !metadata.is_file() {
        return Err(invalid());
    }
    let copy = scratch.join("telethon.sqlite");
    // The upgrade stops 9.x first. If something still writes the file, the
    // copy could mix moments, so retry until every watched file and its log
    // are unchanged across the copy, then give up.
    let mut attempts = 0;
    let copied = loop {
        // Never copy while a log exists: then the main file alone is whole.
        watched.no_wal()?;
        let before = watched.stamps()?;
        private_copy(source, &copy)?;
        #[cfg(test)]
        tests::DURING_COPY.with(|hook| hook.borrow().as_ref().map(|f| f(source)));
        let Some(path) = watched.changed(&before)? else {
            break before;
        };
        attempts += 1;
        if attempts == 3 {
            return Err(watched.error(path, Error::SessionInUse(CHANGED)));
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    let mut db = SqliteConnectOptions::new()
        .filename(&copy)
        .create_if_missing(false)
        .disable_statement_logging()
        .connect()
        .await
        .map_err(|_| invalid())?;
    let result = parse(&mut db).await;
    let _ = db.close().await;
    Ok((result?, copied))
}

/// The real path of a file: SQLite resolves symlinks and keeps its sidecars
/// beside the real file, so the copy, the log check and the stamps use it.
/// A missing file keeps its given path.
fn real_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The files whose state decides whether a copy can be published: the
/// source and, while a backup is imported, the live file.
///
/// A best-effort guard, not exclusion. 9.x sets WAL mode on its session,
/// and SQLite deletes `<file>-wal` when the last connection closes cleanly,
/// so the log is usually there while 9.x runs, even right after a
/// checkpoint empties it, and after 9.x died with the file open. But 9.x
/// ignores a failed WAL setup, some 9.x paths never ask for WAL, and another
/// process can remove a running 9.x's log. The exact guard is the lock in
/// [`session_lock`]; this net is for a 9.x older than that lock.
struct Watched {
    paths: Vec<PathBuf>,
}

type Stamp = Option<(u64, std::time::SystemTime, u64)>;
type SessionStamps = (Stamp, Stamp, Stamp);
type Stamps = Vec<SessionStamps>;

fn session_stamps(path: &Path) -> Result<SessionStamps> {
    // A session and its WAL can fit even when the longer journal name cannot.
    let journal = match stamp(&sidecar(path, "-journal")) {
        Err(Error::File(e)) if e.kind() == std::io::ErrorKind::InvalidFilename => None,
        result => result?,
    };
    // SQLite may need the journal to roll back an interrupted transaction.
    // A zero-length journal after a clean commit needs no recovery.
    if journal.is_some_and(|(size, ..)| size > 0) {
        return Err(Error::SessionInUse(JOURNAL_PRESENT));
    }
    Ok((stamp(path)?, stamp(&sidecar(path, "-wal"))?, journal))
}

impl Watched {
    /// `live` is already resolved, once, when the lock was taken.
    fn new(source: &Path, live: &Path) -> Self {
        let mut paths = vec![source.to_owned()];
        if live != source {
            paths.push(live.to_owned());
        }
        Self { paths }
    }

    // With a separate source and live file, either may be the one that
    // changed. The caller alone cannot tell which path to print.
    fn error(&self, path: &Path, error: Error) -> Error {
        if self.paths.len() == 1 {
            error
        } else {
            at_candidate(path, error)
        }
    }

    /// Refuse when any watched file has a write-ahead log, of any size.
    fn no_wal(&self) -> Result<()> {
        for path in &self.paths {
            if exists(&sidecar(path, "-wal")).map_err(|e| self.error(path, e))? {
                return Err(self.error(path, Error::SessionInUse(WAL_PRESENT)));
            }
        }
        Ok(())
    }

    /// Size, mtime and inode of every watched file and its SQLite sidecars.
    fn stamps(&self) -> Result<Stamps> {
        self.paths
            .iter()
            .map(|path| session_stamps(path).map_err(|e| self.error(path, e)))
            .collect()
    }

    fn changed(&self, before: &Stamps) -> Result<Option<&Path>> {
        let after = self.stamps()?;
        Ok(before
            .iter()
            .zip(&after)
            .position(|(a, b)| a != b)
            .map(|i| self.paths[i].as_path()))
    }
}

fn stamp(path: &Path) -> Result<Stamp> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some((m.len(), m.modified()?, inode(&m)))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
fn inode(metadata: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(metadata)
}

#[cfg(not(unix))]
fn inode(_: &fs::Metadata) -> u64 {
    0
}

// Copy into a new file the owner alone can read, whatever the source mode.
fn private_copy(from: &Path, to: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let _ = fs::remove_file(to);
    let mut out = options.open(to)?;
    std::io::copy(&mut fs::File::open(from)?, &mut out)?;
    Ok(())
}

async fn table(db: &mut SqliteConnection, name: &str) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)",
    )
    .bind(name)
    .fetch_one(db)
    .await
    .map_err(|_| invalid())
}

async fn parse(db: &mut SqliteConnection) -> Result<Telethon> {
    // Telethon schema versions 1 to 8 all keep these four columns. Later
    // versions only append columns (takeout_id, tmp_auth_key), which an
    // import does not need: the archive never opens a takeout session.
    if !table(db, "version").await? || !table(db, "sessions").await? {
        return Err(invalid());
    }
    let version: i64 = sqlx::query_scalar("SELECT max(version) FROM version")
        .fetch_one(&mut *db)
        .await
        .map_err(|_| invalid())?;
    if version < 1 {
        return Err(invalid());
    }
    let rows = sqlx::query(
        "SELECT dc_id, server_address, port, auth_key FROM sessions
         WHERE typeof(auth_key) = 'blob' AND length(auth_key) > 0",
    )
    .fetch_all(&mut *db)
    .await
    .map_err(|_| invalid())?;
    // Telethon keeps one row. Several keyed rows would leave the account
    // ambiguous, so refuse rather than guess.
    let row = match rows.as_slice() {
        [] => return Err(Error::Unauthorized),
        [row] => row,
        _ => return Err(invalid()),
    };
    let dc_id: i32 = row.try_get("dc_id").map_err(|_| invalid())?;
    let address: IpAddr = row
        .try_get::<&str, _>("server_address")
        .map_err(|_| invalid())?
        .parse()
        .map_err(|_| invalid())?;
    let port: u16 = row
        .try_get::<i64, _>("port")
        .ok()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .ok_or_else(invalid)?;
    let key: &[u8] = row.try_get("auth_key").map_err(|_| invalid())?;
    let auth_key = Zeroizing::new(<[u8; 256]>::try_from(key).map_err(|_| invalid())?);
    if dc_id <= 0 {
        return Err(invalid());
    }
    let state = if table(db, "update_state").await? {
        updates(db).await?
    } else {
        None
    };
    Ok(Telethon {
        dc_id,
        address,
        port,
        auth_key,
        state,
        peers: entities(db).await,
    })
}

// Telethon saves the account state under id 0 and each channel under its
// bare ID. Dates may be stored as REAL by Python's `timestamp()`.
async fn updates(db: &mut SqliteConnection) -> Result<Option<UpdatesState>> {
    let rows: Vec<(i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT id, coalesce(pts, 0), coalesce(qts, 0),
                CAST(coalesce(date, 0) AS INTEGER), coalesce(seq, 0)
         FROM update_state ORDER BY id",
    )
    .fetch_all(&mut *db)
    .await
    .map_err(|_| invalid())?;
    let narrow = |v: i64| i32::try_from(v).map_err(|_| invalid());
    let Some(&(_, pts, qts, date, seq)) = rows.iter().find(|r| r.0 == 0) else {
        return Ok(None);
    };
    if pts <= 0 {
        // No usable account head: take a fresh baseline like a new login.
        return Ok(None);
    }
    let mut state = UpdatesState {
        pts: narrow(pts)?,
        qts: narrow(qts.max(0))?,
        date: narrow(date.max(0))?,
        seq: narrow(seq.max(0))?,
        channels: Vec::new(),
    };
    for &(id, pts, ..) in rows.iter().filter(|r| r.0 > 0 && r.1 > 0) {
        if PeerId::channel(id).is_none() {
            continue;
        }
        // Keep every checkpoint: the dialog walk caches missing hashes before
        // catch-up, and a kept checkpoint stops it seeding a newer head.
        state.channels.push(ChannelState {
            id,
            pts: narrow(pts)?,
        });
    }
    Ok(Some(state))
}

// Only a basic group can have a usable reference without an access hash.
// Before Telethon 1.24 a channel's mark was the text "-100" plus its ID.
// A nonzero hash distinguishes that spelling from an ordinary group ID.
fn entity(marked: i64, hash: i64) -> Option<PeerInfo> {
    let peer = PeerId::from_bot_api_dialog_id(marked);
    if hash == 0 {
        let chat = peer.filter(|p| p.kind() == PeerKind::Chat)?;
        return Some(PeerInfo::Chat {
            id: chat.bare_id()?,
        });
    }
    let auth = Some(PeerAuth::from_hash(hash));
    match peer.map(PeerId::kind) {
        Some(PeerKind::User) => Some(PeerInfo::User {
            id: marked,
            auth,
            bot: None,
            is_self: None,
        }),
        Some(PeerKind::Channel) => Some(PeerInfo::Channel {
            id: peer?.bare_id()?,
            auth,
            kind: None,
        }),
        // Short legacy marks look like groups. Long ones fall outside
        // the entire Bot API range. Neither spelling has leading zeros.
        Some(PeerKind::Chat) | None => {
            let text = marked.to_string();
            let bare = text.strip_prefix("-100")?;
            if bare.starts_with('0') {
                return None;
            }
            let id = PeerId::channel(bare.parse().ok()?)?.bare_id()?;
            Some(PeerInfo::Channel {
                id,
                auth,
                kind: None,
            })
        }
    }
}

// A broken optional cache must never send a valid live login down
// the damaged-file path, which can select an older backup instead.
async fn entities(db: &mut SqliteConnection) -> Vec<PeerInfo> {
    read_entities(db).await.unwrap_or_else(|_| {
        ta_say::err!("WARNING: Could not read Telethon entities. Continuing without cached peers.");
        Vec::new()
    })
}

async fn read_entities(db: &mut SqliteConnection) -> Result<Vec<PeerInfo>> {
    if !table(db, "entities").await? {
        return Ok(Vec::new());
    }
    let mut rows = sqlx::query("SELECT id, hash FROM entities").fetch(db);
    let mut peers = HashMap::new();
    let mut skipped = 0usize;
    while let Some(row) = rows.try_next().await.map_err(|_| invalid())? {
        match (row.try_get::<i64, _>(0), row.try_get::<i64, _>(1)) {
            (Ok(0), _) => continue, // Telethon's self marker
            (Ok(id), Ok(hash)) if let Some(peer) = entity(id, hash) => {
                // Preserve the old checkpoint lookup's preference for a modern mark.
                if peer.id().bot_api_dialog_id() == Some(id) {
                    peers.insert(peer.id(), peer);
                } else {
                    peers.entry(peer.id()).or_insert(peer);
                }
            }
            _ => skipped += 1,
        }
    }
    if skipped > 0 {
        ta_say::err!("Skipped {skipped} unusable Telethon entity rows.");
    }
    Ok(peers.into_values().collect())
}

const fn v4(a: u8, b: u8, c: u8, d: u8) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), 443)
}

// Telegram's test servers (https://core.telegram.org/api/auth#test-accounts).
// Pair them so an imported test session never routes another DC to production.
const TEST_DCS: [(i32, SocketAddrV4, Ipv6Addr); 3] = [
    (
        1,
        v4(149, 154, 175, 10),
        Ipv6Addr::new(0x2001, 0xb28, 0xf23d, 0xf001, 0, 0, 0, 0xe),
    ),
    (
        2,
        v4(149, 154, 167, 40),
        Ipv6Addr::new(0x2001, 0x67c, 0x4e8, 0xf002, 0, 0, 0, 0xe),
    ),
    (
        3,
        v4(149, 154, 175, 117),
        Ipv6Addr::new(0x2001, 0xb28, 0xf23d, 0xf003, 0, 0, 0, 0xe),
    ),
];

fn dc_options(session: &Telethon) -> HashMap<i32, DcOption> {
    let test = TEST_DCS.iter().any(|(_, ipv4, ipv6)| {
        session.address == IpAddr::V4(*ipv4.ip()) || session.address == IpAddr::V6(*ipv6)
    });
    let mut options = if test {
        TEST_DCS
            .iter()
            .map(|&(id, ipv4, ipv6)| {
                let ipv6 = SocketAddrV6::new(ipv6, 443, 0, 0);
                (
                    id,
                    DcOption {
                        id,
                        ipv4,
                        ipv6,
                        auth_key: None,
                    },
                )
            })
            .collect()
    } else {
        grammers_session::SessionData::default().dc_options
    };
    let mut home = options.remove(&session.dc_id).unwrap_or(DcOption {
        id: session.dc_id,
        ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        auth_key: None,
    });
    match session.address {
        IpAddr::V4(ip) => {
            home.ipv4 = SocketAddrV4::new(ip, session.port);
            if home.ipv6.ip().is_unspecified() {
                home.ipv6 = SocketAddrV6::new(ip.to_ipv6_mapped(), session.port, 0, 0);
            }
        }
        IpAddr::V6(ip) => home.ipv6 = SocketAddrV6::new(ip, session.port, 0, 0),
    }
    home.auth_key = Some(*session.auth_key);
    options.insert(home.id, home);
    options
}

async fn write(session: &Telethon, staged: &Path, destination: &Path) -> Result<Imported> {
    let store = store::open_at(staged, true, destination).await?;
    let fail = |_| Error::Store;
    for option in dc_options(session).values() {
        store.set_dc_option(option).await.map_err(fail)?;
    }
    store.set_home_dc_id(session.dc_id).await.map_err(fail)?;
    store
        .cache_peers(session.peers.clone())
        .await
        .map_err(fail)?;
    if let Some(state) = &session.state {
        store.initialize(state, &[]).await.map_err(fail)?;
    }
    // The staged folder is renamed next: SQLite must have closed the file.
    store.close().await.map_err(fail)?;
    Ok(Imported {
        dc_id: session.dc_id,
        auth_key_id: u64::from_le_bytes(
            grammers_crypto::AuthKey::from_bytes(*session.auth_key).key_id(),
        ),
        update_state: session.state.is_some(),
    })
}

fn publish(staged: &Path, store_dir: &Path, parent: &Path) -> Result<()> {
    // Open the parent first, so nothing after the rename can fail the import.
    #[cfg(unix)]
    let parent = fs::File::open(parent)?;
    #[cfg(not(unix))]
    let _ = parent;
    if let Err(e) = rename_new(staged, store_dir) {
        // Lost a race with another importer or a new login.
        return Err(if exists(store_dir)? {
            already_exists()
        } else {
            e.into()
        });
    }
    // Best effort: if the rename is lost in a crash, the next start imports
    // again from the unchanged Telethon file.
    #[cfg(unix)]
    let _ = parent.sync_all();
    Ok(())
}

// Never replace a directory another process created meanwhile, even an empty
// one. Where the kernel has no such rename, check first.
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;
        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {}
            #[cfg(target_vendor = "apple")]
            Err(Errno::NOTSUP) => {}
            result => return result.map_err(Into::into),
        }
    }
    // Where the flag is missing. On Unix an empty directory created between
    // this check and the rename can still be replaced. Windows never renames a
    // directory over an existing one, so there the rename itself refuses and
    // the check after it only gives that error its kind.
    match to.symlink_metadata() {
        Ok(_) => return Err(std::io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::rename(from, to).map_err(|e| {
        if cfg!(windows) && to.symlink_metadata().is_ok() {
            std::io::ErrorKind::AlreadyExists.into()
        } else {
            e
        }
    })
}
