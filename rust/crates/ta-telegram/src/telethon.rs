//! One-way import of a Telethon (9.x) SQLite session into the native store.
//!
//! The Telethon file is never opened in place. Its bytes (and any write-ahead
//! log) are copied into a private staging directory next to the target, and
//! only the copy is opened. The native store is built in that staging
//! directory and renamed into place once complete, so a crash leaves either
//! no store or a whole one. Rolling back to 9.x keeps using the old file.
use crate::{Error, Result, store};
use grammers_session::{
    Session,
    types::{ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, UpdatesState},
};
use sqlx::{ConnectOptions, Connection, Row, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    path::{Path, PathBuf},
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
    channels: Vec<PeerInfo>,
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
    let store_dir = &store_dir(session_path);
    if exists(store_dir)? {
        return Ok(None);
    }
    let (mut damaged, mut keyless) = (None, false);
    for source in telethon_files(session_path) {
        if !exists(&source)? {
            continue;
        }
        match import(&source, store_dir).await {
            Ok(imported) => return Ok(Some(imported)),
            // A file still being written is not damage: stop, never fall
            // back to an older backup while 9.x may still be running.
            Err(Error::Invalid(BUSY)) => return Err(Error::Invalid(BUSY)),
            // Mirror 9.x: an empty, damaged or logged-out file falls through
            // to its backups. Report the first damage if none can be used.
            Err(e @ Error::Invalid(_)) => {
                damaged.get_or_insert(e);
            }
            Err(Error::Unauthorized) => keyless = true,
            // Another process finished the same import first.
            Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(None);
            }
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

/// Why an import stops instead of trying the 9.x backups.
const BUSY: &str = "Telethon session still being written; stop 9.x first";

/// Build a new native store at `store_dir` from the Telethon file `source`.
/// Refuses an existing `store_dir` with `ErrorKind::AlreadyExists`, and a file
/// without an authorization key with `Error::Unauthorized`. `source` is only
/// read, never opened for writing.
pub async fn import(source: &Path, store_dir: &Path) -> Result<Imported> {
    if exists(store_dir)? {
        return Err(already_exists());
    }
    let parent = match store_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
        _ => PathBuf::from("."),
    };
    // Private staging on the same file system, so the final rename is atomic
    // and the copied key never lands in a shared temporary directory.
    let holder = staging(&parent)?;
    let session = read(source, holder.path()).await?;
    let staged = holder.path().join("store");
    let imported = write(&session, &staged).await?;
    publish(&staged, store_dir, &parent)?;
    Ok(imported)
}

fn staging(parent: &Path) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".ta-telethon-import-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir_in(parent)?)
}

/// Move a store this process holds open out of its path, into a private
/// directory beside it that is deleted on drop. Call it while the store's
/// lock is still held, so no other start can open the store by its path
/// before the deletion. On error nothing moves.
pub(crate) fn discard(store_dir: &Path) -> Result<tempfile::TempDir> {
    let parent = match store_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let holder = staging(parent)?;
    fs::rename(store_dir, holder.path().join("store"))?;
    Ok(holder)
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
    Error::Invalid("Telethon session")
}

async fn read(source: &Path, scratch: &Path) -> Result<Telethon> {
    let metadata = fs::metadata(source)?;
    if !metadata.is_file() {
        return Err(invalid());
    }
    // A 9.x container sets WAL mode, so the newest key can still sit in the
    // log. Copy both; SQLite replays the log into the copy, not the original.
    let copy = scratch.join("telethon.sqlite");
    let mut wal = source.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    // The upgrade stops 9.x first. If something still writes the file, the
    // database and its log could be copied from different moments, so
    // retry until both are unchanged across the copy, then give up.
    let mut stable = false;
    for _ in 0..3 {
        let before = (stamp(source)?, stamp(&wal)?);
        private_copy(source, &copy)?;
        #[cfg(test)]
        tests::DURING_COPY.with(|hook| hook.borrow().as_ref().map(|f| f(source)));
        let _ = fs::remove_file(scratch.join("telethon.sqlite-wal"));
        if before.1.is_some() {
            // A checkpoint can delete the log between the stamp and the
            // copy. The stamps then differ, so the attempt is retried.
            match private_copy(&wal, &scratch.join("telethon.sqlite-wal")) {
                Err(Error::File(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                other => other?,
            }
        }
        if before == (stamp(source)?, stamp(&wal)?) {
            stable = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    if !stable {
        return Err(Error::Invalid(BUSY));
    }
    let mut db = SqliteConnectOptions::new()
        .filename(&copy)
        .create_if_missing(false)
        .disable_statement_logging()
        .connect()
        .await
        .map_err(|_| invalid())?;
    let result = parse(&mut db).await;
    let _ = db.close().await;
    result
}

type Stamp = Option<(u64, std::time::SystemTime)>;

fn stamp(path: &Path) -> Result<Stamp> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some((m.len(), m.modified()?))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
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
    let (state, channels) = if table(db, "update_state").await? {
        updates(db).await?
    } else {
        (None, Vec::new())
    };
    Ok(Telethon {
        dc_id,
        address,
        port,
        auth_key,
        state,
        channels,
    })
}

// Telethon saves the account state under id 0 and each channel under its
// bare ID. Dates may be stored as REAL by Python's `timestamp()`.
async fn updates(db: &mut SqliteConnection) -> Result<(Option<UpdatesState>, Vec<PeerInfo>)> {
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
        return Ok((None, Vec::new()));
    };
    if pts <= 0 {
        // No usable account head: take a fresh baseline like a new login.
        return Ok((None, Vec::new()));
    }
    let mut state = UpdatesState {
        pts: narrow(pts)?,
        qts: narrow(qts.max(0))?,
        date: narrow(date.max(0))?,
        seq: narrow(seq.max(0))?,
        channels: Vec::new(),
    };
    let entities = table(db, "entities").await?;
    let mut peers = Vec::new();
    for &(id, pts, ..) in rows.iter().filter(|r| r.0 > 0 && r.1 > 0) {
        let Some(dialog) = PeerId::channel(id).and_then(PeerId::bot_api_dialog_id) else {
            continue;
        };
        // Telethon before 1.24 marked channels as the text "-100" followed by
        // the ID, which differs from -(10^12 + ID) for IDs below 10^9.
        let legacy: i64 = format!("-100{id}").parse().unwrap_or(dialog);
        let hash: Option<i64> = if entities {
            sqlx::query_scalar(
                "SELECT hash FROM entities WHERE id IN (?, ?) AND hash != 0
                 ORDER BY id = ? DESC LIMIT 1",
            )
            .bind(dialog)
            .bind(legacy)
            .bind(dialog)
            .fetch_optional(&mut *db)
            .await
            .map_err(|_| invalid())?
        } else {
            None
        };
        // Keep every checkpoint: the dialog walk caches missing hashes before
        // catch-up, and a kept checkpoint stops it seeding a newer head.
        state.channels.push(ChannelState {
            id,
            pts: narrow(pts)?,
        });
        if let Some(hash) = hash {
            peers.push(PeerInfo::Channel {
                id,
                auth: Some(PeerAuth::from_hash(hash)),
                kind: None,
            });
        }
    }
    Ok((Some(state), peers))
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

async fn write(session: &Telethon, staged: &Path) -> Result<Imported> {
    let store = store::open(staged, true).await?;
    let fail = |_| Error::Store;
    for option in dc_options(session).values() {
        store.set_dc_option(option).await.map_err(fail)?;
    }
    store.set_home_dc_id(session.dc_id).await.map_err(fail)?;
    if let Some(state) = &session.state {
        store
            .cache_peers(session.channels.clone())
            .await
            .map_err(fail)?;
        store.initialize(state, &[]).await.map_err(fail)?;
    }
    drop(store);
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
    // Only where the flag is missing: a directory created between this
    // check and the rename can still be replaced.
    match to.symlink_metadata() {
        Ok(_) => return Err(std::io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::rename(from, to)
}
