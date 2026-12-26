// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Archive, Client, Document, Error, Prepared, Result, download_failed, store::Prior};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

pub(super) const HISTORY_TRIES: usize = 3;

pub(super) enum Download {
    Deferred,
    Pending(Option<Missing>),
    Stored(FileRecord),
    // The file of a row from before file IDs were recorded, kept as the
    // row names it, with the stored path this sweep inspected.
    Kept(FileRecord, String),
    // A downloaded row from before file IDs were recorded whose name does
    // not prove it holds this file, while that file is there and whole. It
    // stays exactly as it is, as in 9.x.
    Untouched,
}

pub(super) struct Missing {
    stored: String,
    path: PathBuf,
}

impl Missing {
    // A later batch or listener can repair the same path while this
    // download is in flight. Recheck before demoting a completed row.
    pub(super) fn still_missing(&self) -> Option<&str> {
        let parent = self.path.parent()?;
        if !parent.is_dir() {
            return None;
        }
        let shared = parent.parent()?.join("_shared");
        let gone = match self.path.symlink_metadata() {
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            Ok(_) => missing_target(&self.path, &shared).ok()?.is_some(),
        };
        gone.then_some(&self.stored)
    }
}

pub(super) struct FileRecord {
    pub path: PathBuf,
    pub name: String,
    pub size: i64,
    pub hash: String,
}

fn filename(doc: &Document) -> String {
    if doc.name.is_empty() {
        return format!("{}.bin", doc.id);
    }
    let mut name: String = doc
        .name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if (c as u32) < 32 || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    name.truncate(name.trim_end_matches(['.', ' ']).len());
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if name.is_empty()
        || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
    {
        name.insert(0, '_');
    }
    let ext = name
        .rfind('.')
        .filter(|&i| i > 0 && name.len() - i <= 16)
        .unwrap_or(name.len());
    let (stem, suffix) = name.split_at(ext);
    let prefix = format!("{}_", doc.id);
    let mut cut = stem.len().min(143 - 40 - prefix.len() - suffix.len());
    while !stem.is_char_boundary(cut) {
        cut -= 1
    }
    let stem = if suffix.is_empty() {
        stem[..cut].trim_end_matches(['.', ' '])
    } else {
        &stem[..cut]
    };
    format!("{prefix}{stem}{suffix}")
}

/// A stored name may locate an existing file only when it names this
/// document. Both Python shapes carry the ID: `<id>_<name>` and `<id>.<ext>`.
/// Reject anything a filesystem could refuse or resolve elsewhere.
fn stored(name: &str, doc: &Document) -> bool {
    let scoped = name
        .strip_prefix(&doc.id.to_string())
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with(['_', '.']));
    scoped
        && name.len() <= 255
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| (c as u32) < 32 || "/\\<>:\"|?*".contains(c))
        && Path::new(name).file_name() == Some(std::ffi::OsStr::new(name))
}

/// The identity of a file or directory already counted. On Unix it is the
/// device and inode, so a hard link counts once. Windows has no cheap inode in
/// std, so only directories get one (their real path), which stops repeated
/// links to one folder; files there count per path.
#[cfg(unix)]
type Seen = (u64, u64);

#[cfg(unix)]
fn id_of(_path: &Path, meta: &fs::Metadata) -> Option<Seen> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn first_sight(seen: &mut HashSet<Seen>, path: &Path, meta: &fs::Metadata) -> bool {
    id_of(path, meta).is_some_and(|id| seen.insert(id))
}

#[cfg(not(unix))]
type Seen = PathBuf;

#[cfg(not(unix))]
fn id_of(path: &Path, _meta: &fs::Metadata) -> Option<Seen> {
    fs::canonicalize(path).ok()
}

#[cfg(not(unix))]
fn first_sight(_seen: &mut HashSet<Seen>, _path: &Path, _meta: &fs::Metadata) -> bool {
    true
}

/// The size of the archive at `BACKUP_PATH`, media, SQLite database and
/// everything else in it, as 9.x counts it. The backup and the viewer show
/// the same figure because both ask here.
pub fn archive_size(backup_path: &Path, database: Option<&DatabaseFile>) -> u64 {
    disk_size(backup_path, &backup_path.join("media"), database)
}

/// The SQLite file of the open archive. 9.x closes its connections before it
/// counts, so SQLite has copied everything into this file and removed the
/// files it keeps beside it. The connections of this program stay open.
pub struct DatabaseFile {
    /// The path as SQLite uses it: it names the files beside it from this.
    path: PathBuf,
    /// The size of the file once everything is copied into it.
    size: u64,
}

impl DatabaseFile {
    /// `None` for PostgreSQL and for a database in memory.
    pub async fn of(db: &ta_db::Database) -> sqlx::Result<Option<Self>> {
        let ta_db::Database::Sqlite(pool) = db else {
            return Ok(None);
        };
        let (path, size): (String, i64) = sqlx::query_as(
            "SELECT d.file,c.page_count*s.page_size FROM pragma_database_list d,
             pragma_page_count c,pragma_page_size s WHERE d.name='main'",
        )
        .fetch_one(pool)
        .await?;
        Ok((!path.is_empty()).then(|| Self {
            path: path.into(),
            size: size as u64,
        }))
    }
}

/// How the walk knows the database and the files SQLite keeps beside it.
struct Own {
    main: PathBuf,
    id: Option<Seen>,
    given: PathBuf,
    size: u64,
}

impl Own {
    fn new(file: &DatabaseFile) -> Option<Self> {
        let main = fs::canonicalize(&file.path).ok()?;
        Some(Self {
            id: id_of(&main, &fs::metadata(&main).ok()?),
            main,
            given: fs::canonicalize(file.path.parent()?)
                .ok()?
                .join(file.path.file_name()?),
            size: file.size,
        })
    }

    /// What the file at `path` counts when it belongs to the database.
    fn size_of(&self, path: &Path, meta: &fs::Metadata) -> Option<u64> {
        let name = path.file_name()?;
        // By any of its hard links on Unix. Elsewhere the identity is the real
        // path, too slow to ask for every file.
        if (cfg!(unix) || Some(name) == self.main.file_name()) && id_of(path, meta) == self.id {
            return Some(self.size);
        }
        let name = name.to_str()?;
        let base = ["-wal", "-shm", "-journal"]
            .iter()
            .find_map(|suffix| name.strip_suffix(suffix))?;
        // Each program names these files from the path it was given, so on a
        // disk that ignores case the spelling can differ from the database's.
        let base = path.with_file_name(base);
        if fs::canonicalize(&base).ok()? != self.main {
            return None;
        }
        // SQLite follows a link first on Unix, but not on Windows. So a file
        // beside a link is SQLite's only when SQLite was given that link.
        let ours = !base.is_symlink()
            || fs::canonicalize(base.parent()?)
                .ok()?
                .join(base.file_name()?)
                == self.given;
        ours.then_some(0)
    }
}

/// Whether a link named `name` directly in the media root is a chat folder.
/// It mirrors the rule of `ta_export::media::readable_in`: only a link whose
/// name is a chat id, directly in the root, may lead to another disk. Every
/// other link stays unread, so a link to `/` or a nested one is never walked.
fn chat_folder_link(name: &OsStr) -> bool {
    name.to_str().is_some_and(|n| n.parse::<i64>().is_ok())
}

/// The size of the files under `root`. `media` is the media folder, `root`
/// itself or a folder in it, which may be a link to another disk.
pub(super) fn disk_size(root: &Path, media: &Path, database: Option<&DatabaseFile>) -> u64 {
    let own = database.and_then(Own::new);
    let mut seen = HashSet::new();
    let Ok(meta) = fs::metadata(root) else {
        return 0;
    };
    if !meta.is_dir() {
        return 0;
    }
    // The media folder can be a link to a folder that the walk also meets under
    // its own path, in any order, so it is known by its identity.
    let media_id = fs::metadata(media).ok().and_then(|m| id_of(media, &m));
    let id = id_of(root, &meta);
    let in_media = id.is_some() && id == media_id;
    seen.extend(id);
    walk_disk_size(
        root,
        in_media,
        media,
        media_id.as_ref(),
        own.as_ref(),
        &mut seen,
    )
}

/// `in_media`: `dir` is the media folder, whose links may be chat folders.
fn walk_disk_size(
    dir: &Path,
    in_media: bool,
    media: &Path,
    media_id: Option<&Seen>,
    own: Option<&Own>,
    seen: &mut HashSet<Seen>,
) -> u64 {
    let enter = |path: &Path, meta: &fs::Metadata, seen: &mut HashSet<Seen>| {
        let id = id_of(path, meta)?;
        let in_media = Some(&id) == media_id;
        seen.insert(id)
            .then(|| walk_disk_size(path, in_media, media, media_id, own, seen))
    };
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            let path = entry.path();
            if kind.is_file() {
                let meta = entry.metadata().ok()?;
                first_sight(seen, &path, &meta).then(|| {
                    own.and_then(|own| own.size_of(&path, &meta))
                        .unwrap_or(meta.len())
                })
            } else if kind.is_dir() {
                enter(&path, &entry.metadata().ok()?, seen)
            } else if kind.is_symlink()
                && (path == media || in_media && chat_folder_link(&entry.file_name()))
            {
                let meta = fs::metadata(&path).ok()?;
                meta.is_dir().then(|| enter(&path, &meta, seen)).flatten()
            } else {
                None
            }
        })
        .sum()
}

/// [ta_files::denied] for a file, about the folder that holds it.
fn denied(file: &Path) -> impl Fn(std::io::Error) -> std::io::Error {
    move |e| ta_files::denied(file.parent().unwrap_or(file), e)
}

fn directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|e| ta_files::denied(path, e))?;
    if !path.symlink_metadata()?.is_dir() {
        return Err(Error::Storage);
    }
    Ok(())
}

/// The media folder or a chat folder, which may be a link to another disk:
/// 9.x writes through either (telegram_backup.py:5401-5406). Only _shared
/// and its buckets must be real folders, as 9.x confines links into it
/// (message_utils.py:330-338).
fn dir_or_link(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|e| ta_files::denied(path, e))?;
    if !path.is_dir() {
        return Err(Error::Storage);
    }
    Ok(())
}

/// Hash a file under one of `bases`. With an expected size the file must
/// have exactly that size, which can be 0. Without one any size is taken,
/// and the caller compares the hash.
fn inspect(path: &Path, bases: &[&Path], expected: Option<u64>) -> Result<Option<(String, i64)>> {
    let target = match path.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(denied(path)(e).into()),
    };
    if !bases.iter().any(|base| target.starts_with(base)) || !target.is_file() {
        return Err(Error::Storage);
    }
    let mut file = fs::File::open(&target).map_err(denied(&target))?;
    if let Some(n) = expected
        && file.metadata()?.len() != n
    {
        return Ok(None);
    }
    // sha2 0.11 no longer implements io::Write, so feed the hasher by hand.
    let mut digest = Sha256::new();
    let mut size: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        digest.update(&buf[..n]);
        size += n as u64;
    }
    if expected.is_some_and(|n| size != n) {
        return Ok(None);
    }
    Ok(Some((
        hex::encode(digest.finalize()),
        size.try_into().map_err(|_| Error::Storage)?,
    )))
}

/// A downloaded row whose name does not prove it holds this file, as in
/// 9.x: the file stays as it is while it is there and whole, or while the
/// media root is not visibly there. `None` leaves the row untouched.
/// Otherwise this file downloads into its own place, never over the old
/// file, with the evidence that the old file is gone when it is.
fn unproven(root: &Path, stored: &str, size: u64) -> Result<Option<Option<Missing>>> {
    let Some(root) = ta_media::integrity::visible_media_root(root) else {
        return Ok(None);
    };
    let Some(old) = ta_media::layout::resolve_stored_media_path(&root, Path::new(stored)) else {
        return Ok(Some(None));
    };
    let gone = Missing {
        stored: stored.to_owned(),
        path: old.clone(),
    };
    // Follow a link: a target that cannot be resolved, also under a missing
    // _shared folder, is a file that is gone. The old target is never touched.
    match old.metadata() {
        Ok(m) => Ok((m.is_file() && m.len() < size).then_some(None)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(
            ta_media::integrity::missing_under_root(&old, &root).then_some(gone),
        )),
        Err(e) => Err(e.into()),
    }
}

// Inspect the entry itself. A shared pointer whose own backing store is
// offline is not a missing entry, even if following it returns NotFound.
fn missing_target(path: &Path, shared: &Path) -> Result<Option<PathBuf>> {
    let Ok(link) = fs::read_link(path) else {
        return Ok(None);
    };
    // A link into _shared is restored even when the whole folder is gone,
    // whatever DEDUPLICATE_MEDIA says for new files.
    directory(shared)?;
    let target = path.parent().ok_or(Error::Storage)?.join(link);
    let parent = target.parent().ok_or(Error::Storage)?;
    let folder = match parent.canonicalize() {
        Ok(folder) if folder.starts_with(shared) => folder,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && parent
                    .parent()
                    .and_then(|p| p.canonicalize().ok())
                    .as_deref()
                    == Some(shared) =>
        {
            let bucket = parent
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or(Error::Storage)?;
            if bucket.len() != 2 || !bucket.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::Storage);
            }
            shared.join(bucket)
        }
        _ => return Err(Error::Storage),
    };
    let target = folder.join(target.file_name().ok_or(Error::Storage)?);
    match target.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(target)),
        Ok(_) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// Older downloads can stop with a short file at the chat path, or with a
// chat link to a short shared file. Only complete that file if the verified
// file starts with every byte of it, so every link to it heals. The
// publisher rechecks under its lock.
fn short_file(path: &Path, shared: &Path) -> Option<PathBuf> {
    match path.symlink_metadata() {
        Ok(entry) if entry.is_file() => Some(path.to_owned()),
        Ok(entry) if entry.is_symlink() => path
            .canonicalize()
            .ok()
            .filter(|old| old.starts_with(shared) && old.is_file()),
        _ => None,
    }
}

fn complete(old: &Path, verified: &Path) -> Result<()> {
    let size = verified.metadata()?.len();
    if old.metadata()?.len() >= size {
        return Err(Error::Storage);
    }
    ta_media::atomic::replace_prefix(old, verified, size).map_err(denied(old))?;
    ta_say::say!(
        Info,
        "telegram_backup",
        "Replaced a media file whose earlier download had stopped early"
    );
    Ok(())
}

// Another writer can publish the same verified bytes first. Its file is
// accepted; a file with any other bytes is not.
fn identical(path: &Path, verified: &Path) -> bool {
    let size = |p: &Path| p.metadata().ok().filter(|m| m.is_file()).map(|m| m.len());
    let hash = ta_media::atomic::compute_file_hash;
    size(path).is_some_and(|n| size(verified) == Some(n))
        && matches!((hash(path), hash(verified)), (Ok(a), Ok(b)) if a == b)
}

fn link(path: &Path, shared: &Path, target: &Path) -> Result<()> {
    place_link(path, shared, target).or_else(|e| {
        if identical(path, target) {
            Ok(())
        } else {
            Err(e)
        }
    })
}

fn place_link(path: &Path, shared: &Path, target: &Path) -> Result<()> {
    if path.canonicalize().is_ok_and(|p| p == target) {
        return Ok(());
    }
    let suffix = target.strip_prefix(shared).map_err(|_| Error::Storage)?;
    if let Some(old) = short_file(path, shared) {
        return complete(&old, target);
    }
    // Join by parts: Windows cannot follow a link target that holds `/`. A
    // chat folder linked to another disk names the file by its whole path:
    // `..` would leave that disk, and 9.x's relative link breaks there.
    let real_folder = path.parent().and_then(|p| p.canonicalize().ok());
    let relative = if real_folder.as_deref().and_then(Path::parent) == shared.parent() {
        Path::new("..").join("_shared").join(suffix)
    } else {
        target.to_owned()
    };
    // Restore the old name without touching any chat's link. Other chats
    // and historical versions may still refer to that exact name.
    if let Some(old) = missing_target(path, shared)? {
        refill(&old, || {
            directory(old.parent().ok_or(Error::Storage)?)?;
            if fs::hard_link(target, &old).is_err() {
                copy_new(target, &old)?;
            }
            Ok(())
        })?;
        if path.canonicalize()? != old {
            return Err(Error::Storage);
        }
        return Ok(());
    }
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&relative, path);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&relative, path);
    let Err(e) = linked else {
        return Ok(());
    };
    if e.kind() != std::io::ErrorKind::AlreadyExists {
        ta_say::say!(
            Warn,
            "message_utils",
            "Symlink not supported, using direct path: {:?}",
            e.kind()
        );
    }
    copy_new(target, path)
}

/// Write `missing`, the file behind a broken link. One that another writer
/// put back meanwhile is no failure to report.
fn refill(missing: &Path, write: impl FnOnce() -> Result<()>) -> Result<()> {
    write().inspect_err(|e| {
        if !missing.is_file() {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not restore the file behind a broken media link: {e}"
            );
        }
    })
}

fn copy_new(target: &Path, path: &Path) -> Result<()> {
    let mut tmp = ta_files::builder()
        .tempfile_in(path.parent().ok_or(Error::Storage)?)
        .map_err(denied(path))?;
    std::io::copy(
        &mut fs::File::open(target).map_err(denied(target))?,
        &mut tmp,
    )?;
    tmp.as_file().sync_all()?;
    ta_files::publish(tmp.into_temp_path(), path).map_err(denied(path))?;
    Ok(())
}

// Keep the legacy byte adapter out of the file-backed transport path.
pub(super) async fn save_bytes(path: &Path, bytes: Vec<u8>) -> Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut tmp = ta_files::builder().tempfile_in(path.parent().ok_or(Error::Storage)?)?;
        tmp.write_all(&bytes)?;
        ta_files::publish(tmp.into_temp_path(), &path)?;
        Ok(())
    })
    .await
    .map_err(|_| Error::Storage)?
}

// Each attempt owns its directory, including any partials left by the
// transport. Keep it on the shared volume for no-copy publication.
struct Stage(TempDir);

impl Stage {
    fn new(shared: &Path) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".history-").suffix(".part");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let stage = builder.tempdir_in(shared);
        Ok(Self(stage.map_err(|e| ta_files::denied(shared, e))?))
    }

    fn path(&self) -> PathBuf {
        self.0.path().join("payload")
    }

    async fn receive(
        shared: &Path,
        client: &mut impl Client,
        chat: i64,
        message: i64,
        doc: &Document,
    ) -> Result<(Self, String, i64)> {
        let stage = Self::new(shared)?;
        let path = stage.path();
        // As in 9.x, a document declared as 0 bytes is an empty file.
        // There is nothing to transfer, so Telegram is not asked.
        if doc.size == 0 {
            fs::write(&path, b"")?;
        } else {
            client.download_to(chat, message, doc, &path).await?;
        }
        let expected = doc.size;
        // Keep the directory guard in this future so cancellation unlinks
        // the payload even if the blocking read hasn't finished.
        let (hash, size) = tokio::task::spawn_blocking(move || {
            if !path.symlink_metadata()?.is_file() {
                return Err(Error::Storage);
            }
            let staging = path.parent().ok_or(Error::Storage)?.canonicalize()?;
            inspect(&path, &[&staging], Some(expected))?.ok_or(Error::ShortDownload)
        })
        .await
        .map_err(|_| Error::Storage)??;
        Ok((stage, hash, size))
    }

    fn publish(&self, target: &Path) -> Result<()> {
        let path = self.path();
        let file = fs::File::options().write(true).open(&path)?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&path, target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(Error::Storage),
            // A bucket can be a separate mount, or lack hard links.
            Err(_) => copy_new(&path, target),
        }
    }
}

struct Destination {
    path: PathBuf,
    // The row's file_path: the chat path below the media folder as
    // configured, as 9.x's os.path.join(MEDIA_PATH, chat, name). `path`
    // is the same file below the resolved folder, for the checks.
    stored: PathBuf,
    name: String,
    shared: PathBuf,
    expected_hash: Option<String>,
    adopted: bool,
    deduplicate: bool,
}

impl Destination {
    fn prepare(
        root: &Path,
        chat: i64,
        name: String,
        prior: Option<(String, Option<String>)>,
        deduplicate: bool,
    ) -> Result<(Self, Option<Missing>)> {
        dir_or_link(root)?;
        let named = std::path::absolute(root)?.join(chat.to_string());
        let root = root.canonicalize()?;
        let folder = root.join(chat.to_string());
        // The chat folder as it resolves, if it is there yet.
        let real_folder = folder.canonicalize().ok();
        let shared = root.join("_shared");
        if deduplicate {
            directory(&shared)?;
        }
        let mut path = folder.join(&name);
        let mut missing = None;
        let mut expected_hash = None;
        let mut adopted = false;
        if let Some((stored, hash)) = prior {
            expected_hash = hash.filter(|h| !h.is_empty());
            let old = root.join(&stored);
            // Check the parent before creating it. A vanished mount is
            // insufficient evidence to demote a previously complete row.
            if real_folder.is_some()
                && old.parent().and_then(|p| p.canonicalize().ok()) == real_folder
                && let Some(file) = old.file_name()
            {
                let old = folder.join(file);
                match old.symlink_metadata() {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing = Some(Missing { stored, path: old })
                    }
                    Ok(_) => {
                        if missing_target(&old, &shared)?.is_some() {
                            missing = Some(Missing {
                                stored,
                                path: old.clone(),
                            });
                        }
                        path = old;
                        adopted = true;
                    }
                    Err(e) => return Err(denied(&old)(e).into()),
                }
            }
        }
        dir_or_link(&folder)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(Error::Storage)?
            .to_owned();
        Ok((
            Self {
                path,
                stored: named.join(&name),
                name,
                shared,
                expected_hash,
                adopted,
                deduplicate,
            },
            missing,
        ))
    }

    // Stage next to the final file, so publishing it never copies.
    fn staging(&self) -> Result<&Path> {
        if self.deduplicate {
            Ok(&self.shared)
        } else {
            self.path.parent().ok_or(Error::Storage)
        }
    }

    fn accepts(&self, hash: &str) -> bool {
        self.expected_hash.as_deref().is_none_or(|h| h == hash)
    }

    fn whole(&self, size: u64) -> Result<Option<FileRecord>> {
        let root = self.shared.parent().ok_or(Error::Storage)?;
        let folder = self.path.parent().ok_or(Error::Storage)?.canonicalize()?;
        Ok(inspect(&self.path, &[root, &folder], Some(size))?
            .filter(|(hash, _)| self.accepts(hash))
            .map(|(hash, size)| FileRecord {
                path: self.stored.clone(),
                name: self.name.clone(),
                size,
                hash,
            }))
    }

    fn existing(&self, size: u64) -> Result<Option<FileRecord>> {
        if let Some(file) = self.whole(size)? {
            return Ok(Some(file));
        }
        // Without deduplication a file is only ever at its chat path.
        if !self.deduplicate {
            return Ok(None);
        }
        let mut folders = Vec::new();
        let listed = fs::read_dir(&self.shared);
        for entry in listed.map_err(|e| ta_files::denied(&self.shared, e))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.file_name().len() == 2 {
                folders.push(entry.path())
            }
        }
        folders.sort();
        folders.push(self.shared.clone());
        for folder in folders {
            let candidate = folder.join(&self.name);
            if let Some((hash, size)) = inspect(&candidate, &[&self.shared], Some(size))?
                && self.accepts(&hash)
            {
                link(&self.path, &self.shared, &candidate.canonicalize()?)?;
                return Ok(Some(FileRecord {
                    path: self.stored.clone(),
                    name: self.name.clone(),
                    size,
                    hash,
                }));
            }
        }
        Ok(None)
    }

    fn publish(
        self,
        stage: Stage,
        size: i64,
        hash: String,
        duplicate: Option<String>,
    ) -> Result<FileRecord> {
        // DEDUPLICATE_MEDIA=false keeps each file at its chat path, with no
        // shared copy, as 9.x writes it.
        if !self.deduplicate {
            let placed = (|| -> Result<()> {
                match short_file(&self.path, &self.shared) {
                    Some(old) => complete(&old, &stage.path())?,
                    // A link from before, whose _shared file is gone, gets
                    // that file back under its old name, as `link` restores it.
                    None => match missing_target(&self.path, &self.shared)? {
                        Some(old) => {
                            refill(&old, || {
                                directory(old.parent().ok_or(Error::Storage)?)?;
                                stage.publish(&old)
                            })?;
                            if self.path.canonicalize()? != old {
                                return Err(Error::Storage);
                            }
                        }
                        None => stage.publish(&self.path)?,
                    },
                }
                Ok(())
            })();
            if let Err(e) = placed
                && !identical(&self.path, &stage.path())
            {
                return Err(e);
            }
            return Ok(FileRecord {
                path: self.stored,
                name: self.name,
                size,
                hash,
            });
        }
        let reuse = duplicate
            .and_then(|p| fs::canonicalize(p).ok())
            .filter(|p| p.starts_with(&self.shared))
            .filter(|p| matches!(inspect(p,&[&self.shared],None),Ok(Some((h,_))) if h==hash));
        let target = if let Some(target) = reuse {
            target
        } else {
            let folder = self.shared.join(&hash[..2]);
            directory(&folder)?;
            let target = folder.join(&self.name);
            // Never replace an unrelated blob in a conflicting archive.
            if let Err(e) = stage.publish(&target)
                && !matches!(inspect(&target,&[&self.shared],None)?,Some((h,_)) if h==hash)
                // 9.x fills an empty shared file, for example after a power cut.
                && let Err(late) = complete(&target, &stage.path())
            {
                return Err(match (e, late) {
                    (e @ Error::Denied(_), _) | (_, e @ Error::Denied(_)) => e,
                    _ => Error::Storage,
                });
            }
            target
        };
        link(&self.path, &self.shared, &target)?;
        Ok(FileRecord {
            path: self.stored,
            name: self.name,
            size,
            hash,
        })
    }
}

impl Archive {
    /// Store the item's file, then save its 320 px still for the viewer, as
    /// 9.x does after each download (telegram_backup.py:5537-5549). The
    /// still is best effort: it never changes the download or its row.
    pub(super) async fn document(
        &self,
        client: &mut impl Client,
        chat: i64,
        item: &Prepared,
        tries: usize,
    ) -> Result<Download> {
        let download = self.receive(client, chat, item, tries).await?;
        if let (Download::Stored(file) | Download::Kept(file, _), Some(doc)) =
            (&download, &item.message.document)
        {
            // Compare in one form, whatever form the root is stored in: the
            // resolved root. The chat folder and the file name stay as
            // stored, so a linked chat folder and a link into _shared keep
            // the chat's cache key, which the viewer asks for.
            let folder = file.path.parent().and_then(Path::file_name);
            if let (Ok(root), Some(folder), Some(name)) =
                (self.media.canonicalize(), folder, file.path.file_name())
            {
                let telegram = client.video_thumb(chat, item.message.id, doc);
                let cache = self.thumbnail_cache.as_deref();
                let source = root.join(folder).join(name);
                ta_thumbnails::still::pregenerate(&root, cache, &source, telegram).await;
            }
        }
        Ok(download)
    }

    /// Counted for the one warning at the end of the run.
    pub(super) fn note_broken_link(&self, chat: i64, message: i64, stored: &str) {
        let broken = self.media.canonicalize().is_ok_and(|root| {
            ta_media::layout::resolve_stored_media_path(&root, Path::new(stored)).is_some_and(
                |path| {
                    ta_media::layout::broken_shared_link_target(&path, &root.join("_shared"))
                        .is_some()
                },
            )
        });
        if broken {
            self.broken_links.lock().unwrap().insert((chat, message));
        }
    }

    async fn receive(
        &self,
        client: &mut impl Client,
        chat: i64,
        item: &Prepared,
        tries: usize,
    ) -> Result<Download> {
        let (Some(doc), Some(media)) = (&item.message.document, &item.media) else {
            return Ok(Download::Deferred);
        };
        if media.skip_reason.is_some() {
            return Ok(Download::Deferred);
        }
        if media.file_id != Some(doc.id)
            || media.size.and_then(|v| u64::try_from(v).ok()) != Some(doc.size)
        {
            return Ok(Download::Pending(None));
        }
        let name = media
            .name
            .as_deref()
            .filter(|name| stored(name, doc))
            .map_or_else(|| filename(doc), str::to_owned);
        let mut gone = None;
        let prior = match self.prior_file(chat, item.message.id, doc).await? {
            Some(Prior::Unproven(stored, size)) => {
                let root = self.media.clone();
                let check = tokio::task::spawn_blocking(move || unproven(&root, &stored, size))
                    .await
                    .map_err(|_| Error::Storage)?;
                match check {
                    Ok(Some(missing)) => gone = missing,
                    // An unproven file that is there, or that cannot be
                    // inspected, stays as it is.
                    Ok(None) | Err(_) => return Ok(Download::Untouched),
                }
                None
            }
            Some(Prior::Legacy(path, hash)) => Some((path, hash, false)),
            Some(Prior::Recorded(path, hash)) => Some((path, hash, true)),
            None => None,
        };
        let root = self.media.clone();
        let size = doc.size;
        let dedup = self.deduplicate;
        let setup = tokio::task::spawn_blocking(move || {
            let (dest, missing) = match prior {
                // A row from before file IDs were recorded is reused only
                // as it stands: its own file, present and whole.
                Some((stored, hash, false)) => {
                    let legacy = Destination::prepare(
                        &root,
                        chat,
                        name.clone(),
                        Some((stored.clone(), hash)),
                        dedup,
                    )?;
                    if let (dest, None) = &legacy
                        && dest.adopted
                        && let Some(file) = dest.whole(size)?
                    {
                        return Ok((legacy.0, Ok(Some(file)), None, Some(stored)));
                    }
                    Destination::prepare(&root, chat, name, None, dedup)?
                }
                prior => {
                    Destination::prepare(&root, chat, name, prior.map(|(p, h, _)| (p, h)), dedup)?
                }
            };
            // A failed reuse must keep the evidence that the old file is gone.
            let existing = dest.existing(size);
            Ok::<_, Error>((dest, existing, missing.or(gone), None))
        })
        .await
        .map_err(|_| Error::Storage)?;
        let (dest, existing, missing, kept) = match setup {
            Ok(ready) => ready,
            Err(e) => {
                download_failed(e);
                return Ok(Download::Pending(None));
            }
        };
        match existing {
            Ok(Some(file)) => {
                return Ok(match kept {
                    Some(stored) => Download::Kept(file, stored),
                    None => Download::Stored(file),
                });
            }
            Ok(None) => {}
            Err(e) => {
                download_failed(e);
                return Ok(Download::Pending(missing));
            }
        }
        for _ in 0..tries {
            // The transport owns reference refresh and RPC retries. Retry
            // incomplete reads here without multiplying its network budget.
            let (stage, hash, length) =
                match Stage::receive(dest.staging()?, client, chat, item.message.id, doc).await {
                    Ok(verified) => verified,
                    Err(Error::ShortDownload) => continue,
                    // The client has logged the cause.
                    Err(Error::Client) => return Ok(Download::Pending(missing)),
                    Err(e @ (Error::Storage | Error::Io(_) | Error::Denied(_))) => {
                        download_failed(e);
                        return Ok(Download::Pending(missing));
                    }
                    Err(error) => return Err(error),
                };
            if !dest.accepts(&hash) {
                download_failed("the file differs from the recorded one");
                return Ok(Download::Pending(missing));
            }
            let duplicate = if dest.deduplicate {
                self.duplicate(&hash).await?
            } else {
                None
            };
            let published =
                tokio::task::spawn_blocking(move || dest.publish(stage, length, hash, duplicate))
                    .await
                    .map_err(|_| Error::Storage)?;
            return Ok(match published {
                Ok(file) => Download::Stored(file),
                Err(e) => {
                    download_failed(e);
                    Download::Pending(missing)
                }
            });
        }
        download_failed(Error::ShortDownload);
        Ok(Download::Pending(missing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk_size(root: &Path, media: &Path) -> u64 {
        super::disk_size(root, media, None)
    }

    fn archive_size(backup_path: &Path) -> u64 {
        super::archive_size(backup_path, None)
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_link_that_cannot_be_filled_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shared = root.join("_shared");
        fs::create_dir_all(root.join("44")).unwrap();
        fs::create_dir_all(shared.join("02")).unwrap();
        // The bytes to put back are gone, so neither a link nor a copy works.
        let target = shared.join("02/a.bin");
        let path = root.join("44/a.bin");
        std::os::unix::fs::symlink("../_shared/01/a.bin", &path).unwrap();
        let log = ta_say::capture();
        assert!(place_link(&path, &shared, &target).is_err());
        let line = "WARNING - telegram_archive.telegram_backup - Could not restore the file behind a broken media link: I/O error (NotFound)";
        assert_eq!(log.take(), [line]);
        fs::write(&target, b"abc").unwrap();
        place_link(&path, &shared, &target).unwrap();
        assert!(log.take().is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        // Another writer put the file back first.
        assert!(refill(&target, || Err(Error::Storage)).is_err());
        assert!(log.take().is_empty());
    }

    #[test]
    fn a_missing_unproven_file_downloads_only_under_a_visible_root() {
        let root = tempfile::tempdir().unwrap();
        // An empty root, as a mount point without its disk, is not there.
        assert!(matches!(
            unproven(root.path(), "44/7_scan.bin", 3),
            Ok(None)
        ));
        fs::create_dir(root.path().join("44")).unwrap();
        assert!(matches!(
            unproven(root.path(), "44/7_scan.bin", 3),
            Ok(Some(Some(_)))
        ));
    }

    #[test]
    fn interrupted_direct_copy_must_be_a_strict_prefix_of_the_verified_blob() {
        for (before, repair) in [
            (b"".as_slice(), true),
            (b"ab", true),
            (b"ax", false),
            (b"xyz", false),
            (b"abcd", false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (mut dest, _) =
                Destination::prepare(root.path(), 7, "12.bin".into(), None, true).unwrap();
            dest.expected_hash = Some(hex::encode(Sha256::digest(b"abc")));
            fs::write(&dest.path, before).unwrap();
            let blob = dest.shared.join("12.bin");
            fs::write(&blob, b"abc").unwrap();
            let log = ta_say::capture();
            let result = dest.existing(3);
            assert_eq!(result.is_ok(), repair, "{before:?}");
            let line = "INFO - telegram_archive.telegram_backup - Replaced a media file whose earlier download had stopped early";
            assert_eq!(log.take(), vec![line; usize::from(repair)], "{before:?}");
            if repair {
                let saved = result.unwrap().unwrap();
                assert_eq!(saved.size, 3);
                assert_eq!(saved.hash, hex::encode(Sha256::digest(b"abc")));
            }
            assert_eq!(
                fs::read(&dest.path).unwrap(),
                if repair { b"abc" } else { before }
            );
            assert_eq!(fs::read(blob).unwrap(), b"abc");
        }
    }

    #[test]
    fn concurrent_shared_file_must_match_the_download_hash() {
        for winner in [b"bad", b"abc"] {
            let root = tempfile::tempdir().unwrap();
            let (dest, _) =
                Destination::prepare(root.path(), 7, "12.bin".into(), None, true).unwrap();
            let stage = Stage::new(&dest.shared).unwrap();
            let dir = stage.0.path().to_owned();
            fs::write(stage.path(), b"abc").unwrap();
            let hash = hex::encode(Sha256::digest(b"abc"));
            let bucket = dest.shared.join(&hash[..2]);
            fs::create_dir(&bucket).unwrap();
            let target = bucket.join(&dest.name);
            let chat = dest.path.clone();
            // A different publisher wins after the existing-file check.
            fs::write(&target, winner).unwrap();
            let result = dest.publish(stage, 3, hash, None);
            assert_eq!(result.is_ok(), winner == b"abc");
            assert_eq!(chat.exists(), result.is_ok());
            assert_eq!(fs::read(target).unwrap().as_slice(), winner);
            assert!(!dir.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn disk_size_counts_ordinary_and_linked_chat_folders() {
        const MIB: usize = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        let linked = dir.path().join("linked");
        let outside = dir.path().join("outside.bin");
        fs::create_dir_all(media.join("10")).unwrap();
        fs::create_dir_all(&linked).unwrap();
        fs::write(media.join("10").join("a.bin"), vec![1u8; MIB]).unwrap();
        fs::write(linked.join("b.bin"), vec![2u8; MIB]).unwrap();
        fs::write(&outside, vec![3u8; MIB]).unwrap();
        std::os::unix::fs::symlink(&linked, media.join("44")).unwrap();
        // Arbitrary file links must stay excluded (confinement).
        std::os::unix::fs::symlink(&outside, media.join("10").join("escape.bin")).unwrap();
        assert_eq!(disk_size(&media, &media), (2 * MIB) as u64);
    }

    /// 9.x walks BACKUP_PATH, so the SQLite file counts too. The media folder
    /// and a chat folder can be on another disk, and no other link is followed.
    #[cfg(unix)]
    #[test]
    fn archive_size_counts_the_database_and_linked_media() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let [backup, disk, chat, other] =
            ["backup", "disk", "chat", "other"].map(|name| dir.path().join(name));
        for folder in [&backup, &disk.join("10"), &chat, &other] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(backup.join("telegram_backup.db"), [0; 1000]).unwrap();
        fs::write(disk.join("10/a.bin"), [0; 200]).unwrap();
        fs::write(chat.join("b.bin"), [0; 30]).unwrap();
        fs::write(other.join("c.bin"), [0; 4]).unwrap();
        symlink(&chat, disk.join("44")).unwrap();
        symlink(&other, disk.join("avatars")).unwrap();
        symlink(&other, backup.join("45")).unwrap();
        symlink(&disk, backup.join("media")).unwrap();
        assert_eq!(archive_size(&backup), 1230);
        fs::remove_file(backup.join("media")).unwrap();
        fs::rename(&disk, backup.join("media")).unwrap();
        assert_eq!(archive_size(&backup), 1230);
        assert_eq!(archive_size(&dir.path().join("absent")), 0);
    }

    /// Only the files beside the archive's own database are left out. A file
    /// with such a name anywhere else is a file of the user.
    #[test]
    fn archive_size_leaves_out_only_the_files_sqlite_keeps_beside_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup");
        let chat = backup.join("media/10");
        fs::create_dir_all(&chat).unwrap();
        let path = backup.join("archive.db");
        fs::write(&path, [0; 1000]).unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            fs::write(backup.join(format!("archive.db{suffix}")), [0; 50_000]).unwrap();
        }
        for (n, own) in [
            "media/10/archive.db",
            "media/10/archive.db-wal",
            "media/10/notes-journal",
            "other.db-wal",
            "archive.db-wal.bak",
        ]
        .iter()
        .enumerate()
        {
            fs::write(backup.join(own), vec![0; 1 << n]).unwrap();
        }
        // SQLite still has pages to copy into the file.
        let database = |path| DatabaseFile { path, size: 4000 };
        let size = |path| super::archive_size(&backup, Some(&database(path)));
        assert_eq!(size(path), 4031);
        // The same folder under another path.
        assert_eq!(size(chat.join("../../archive.db")), 4031);
        // A database outside BACKUP_PATH changes nothing in it.
        let outside = dir.path().join("archive.db");
        fs::write(&outside, [0; 1000]).unwrap();
        assert_eq!(size(outside), 151_031);
        assert_eq!(archive_size(&backup), 151_031);
    }

    /// SQLite on Windows names its files after the link, on Unix after the file
    /// behind it. The database is the file, and a file of the user that only
    /// shares a name with one of them counts as it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn archive_size_knows_the_database_behind_a_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let [backup, other] = ["backup", "other"].map(|name| dir.path().join(name));
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(&other).unwrap();
        let write = |path: PathBuf, size: usize| fs::write(path, vec![0; size]).unwrap();
        let size = |path| super::archive_size(&backup, Some(&DatabaseFile { path, size: 4000 }));
        // Out of BACKUP_PATH: `real.db` in it is a file of the user.
        write(other.join("real.db"), 1000);
        symlink(other.join("real.db"), backup.join("archive.db")).unwrap();
        write(backup.join("real.db"), 1);
        write(backup.join("real.db-wal"), 2);
        write(backup.join("archive.db-wal"), 50_000);
        assert_eq!(size(backup.join("archive.db")), 3);
        // Into BACKUP_PATH: the files beside the link are not in it.
        fs::remove_file(backup.join("archive.db")).unwrap();
        fs::remove_file(backup.join("archive.db-wal")).unwrap();
        symlink(backup.join("real.db"), other.join("link.db")).unwrap();
        write(backup.join("link.db-wal"), 8);
        // SQLite was not given this link, so the file beside it is the user's.
        symlink(backup.join("real.db"), backup.join("alias.db")).unwrap();
        write(backup.join("alias.db-wal"), 16);
        assert_eq!(size(other.join("link.db")), 4024);
        // The path SQLite itself gives for a link.
        let url = format!("sqlite:///{}", other.join("new.db").display());
        symlink(backup.join("target.db"), other.join("new.db")).unwrap();
        write(backup.join("target.db"), 0);
        let db = ta_db::Database::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        let file = DatabaseFile::of(&db).await.unwrap().unwrap();
        assert!(backup.join("target.db-wal").exists());
        assert!(!other.join("new.db-wal").exists());
        // Both real.db files, link.db-wal, alias.db-wal and the database.
        assert_eq!(super::archive_size(&backup, Some(&file)), 27 + file.size);
        db.close().await;
    }

    /// The walk meets one of the hard links before the name of the database.
    #[cfg(unix)]
    #[test]
    fn archive_size_knows_the_database_by_a_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup");
        fs::create_dir(&backup).unwrap();
        for place in [&backup, dir.path()] {
            let path = place.join("archive.db");
            fs::write(&path, [0; 1000]).unwrap();
            for n in 0..50 {
                fs::hard_link(&path, backup.join(format!("copy{n}"))).unwrap();
            }
            let file = DatabaseFile { path, size: 4000 };
            assert_eq!(super::archive_size(&backup, Some(&file)), 4000);
            fs::remove_dir_all(&backup).unwrap();
            fs::create_dir(&backup).unwrap();
        }
    }

    /// A disk that ignores case, as on macOS and Windows: the setting, the disk
    /// and an earlier program can each spell the name in their own way.
    #[test]
    fn archive_size_knows_the_database_by_another_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        fs::write(path("archive.db"), [0; 1000]).unwrap();
        if !path("ARCHIVE.db").exists() {
            // Here another spelling is another file, with or without a database.
            fs::write(path("ARCHIVE.db-wal"), [0; 9]).unwrap();
            fs::write(path("Archive.db"), [0; 1]).unwrap();
            fs::write(path("Archive.db-wal"), [0; 2]).unwrap();
            let file = DatabaseFile {
                path: path("archive.db"),
                size: 4000,
            };
            assert_eq!(super::archive_size(dir.path(), Some(&file)), 4012);
            return;
        }
        fs::write(path("notes.db-wal"), [0; 7]).unwrap();
        for wal in ["archive.db-wal", "ARCHIVE.db-wal", "Archive.db-wal"] {
            fs::write(path(wal), [0; 50_000]).unwrap();
            let file = DatabaseFile {
                path: path("ARCHIVE.db"),
                size: 4000,
            };
            assert_eq!(super::archive_size(dir.path(), Some(&file)), 4007, "{wal}");
            fs::remove_file(path(wal)).unwrap();
        }
    }

    /// `media` links to a folder in BACKUP_PATH, which the walk meets under its
    /// own path before or after the link. Its linked chat folder always counts.
    #[test]
    fn archive_size_does_not_depend_on_the_order_of_the_media_link() {
        let mut orders = HashSet::new();
        for n in 0.. {
            // APFS lists `media` first for about one name in a hundred.
            assert!(n < 4000, "one order never came up");
            let dir = tempfile::tempdir().unwrap();
            let [backup, chat, other] =
                ["backup", "chat", "other"].map(|name| dir.path().join(name));
            // The order of a folder's entries can follow their names, a hash of
            // them, or their creation.
            let own = format!("{}{n}", if n % 4 < 2 { 'a' } else { 'z' });
            let (disk, media) = (backup.join(&own), backup.join("media"));
            for folder in [&backup, &chat, &other] {
                fs::create_dir_all(folder).unwrap();
            }
            if n % 2 == 0 {
                fs::create_dir(&disk).unwrap();
                folder_link(&disk, &media);
            } else {
                // A link needs no target yet, except on Windows.
                #[cfg(unix)]
                folder_link(&disk, &media);
                fs::create_dir(&disk).unwrap();
                #[cfg(not(unix))]
                folder_link(&disk, &media);
            }
            fs::write(disk.join("a.bin"), [0; 200]).unwrap();
            fs::write(chat.join("b.bin"), [0; 30]).unwrap();
            fs::write(other.join("c.bin"), [0; 4]).unwrap();
            folder_link(&chat, &disk.join("44"));
            // Only the media folder has chat folders.
            folder_link(&other, &backup.join("45"));
            let first = fs::read_dir(&backup)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .find(|name| name == "media" || *name == *own)
                .unwrap();
            orders.insert(first == "media");
            assert_eq!(archive_size(&backup), 230, "{first:?} first");
            if orders.len() == 2 {
                break;
            }
        }
    }

    #[cfg(unix)]
    fn folder_link(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    // A directory junction needs no privilege, unlike a directory symlink, so
    // the Windows CI job always runs these.
    #[cfg(windows)]
    fn folder_link(target: &Path, link: &Path) {
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J {}", link.display());
    }

    #[cfg(unix)]
    #[test]
    fn disk_size_counts_two_links_to_same_target_once() {
        const MIB: usize = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        let target = dir.path().join("target");
        fs::create_dir_all(&media).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("a.bin"), vec![1u8; MIB]).unwrap();
        std::os::unix::fs::symlink(&target, media.join("44")).unwrap();
        std::os::unix::fs::symlink(&target, media.join("45")).unwrap();
        assert_eq!(disk_size(&media, &media), MIB as u64);
    }

    #[cfg(unix)]
    #[test]
    fn disk_size_link_cycle_terminates_and_counts_once() {
        const MIB: usize = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        let target = dir.path().join("target");
        fs::create_dir_all(&media).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("a.bin"), vec![1u8; MIB]).unwrap();
        std::os::unix::fs::symlink(&target, media.join("44")).unwrap();
        std::os::unix::fs::symlink(&target, target.join("self_loop")).unwrap();
        std::os::unix::fs::symlink(&media, target.join("root_loop")).unwrap();
        assert_eq!(disk_size(&media, &media), MIB as u64);
    }

    #[cfg(unix)]
    #[test]
    fn disk_size_follows_only_chat_folder_links_in_the_root() {
        const MIB: usize = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        let outside = dir.path().join("outside");
        let linked = dir.path().join("linked");
        fs::create_dir_all(media.join("10")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&linked).unwrap();
        fs::write(media.join("10").join("a.bin"), vec![1u8; MIB]).unwrap();
        fs::write(outside.join("big.bin"), vec![2u8; 4 * MIB]).unwrap();
        fs::write(linked.join("b.bin"), vec![3u8; MIB]).unwrap();
        // A nested directory link and a non-numeric root link are not chat
        // folders, so the sweep never walks them.
        std::os::unix::fs::symlink(&outside, media.join("10").join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, media.join("avatars")).unwrap();
        // A numeric link in the root is a linked chat folder and still counts.
        std::os::unix::fs::symlink(&linked, media.join("-1001")).unwrap();
        assert_eq!(disk_size(&media, &media), (2 * MIB) as u64);
    }

    #[cfg(unix)]
    #[test]
    fn disk_size_skips_a_broken_chat_folder_link() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        fs::create_dir_all(media.join("10")).unwrap();
        fs::write(media.join("10").join("a.bin"), [1u8; 100]).unwrap();
        std::os::unix::fs::symlink(dir.path().join("gone"), media.join("44")).unwrap();
        assert_eq!(disk_size(&media, &media), 100);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saved_files_get_the_mode_of_any_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let (bytes, copy) = (dir.path().join("bytes"), dir.path().join("copy"));
        save_bytes(&bytes, vec![1]).await.unwrap();
        copy_new(&bytes, &copy).unwrap();
        ta_files::testing::assert_plain_mode(&bytes);
        ta_files::testing::assert_plain_mode(&copy);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_follow_the_umask() {
        ta_files::testing::under_umasks(&[concat!(
            module_path!(),
            "::saved_files_get_the_mode_of_any_new_file"
        )
        .split_once("::")
        .unwrap()
        .1]);
    }

    #[cfg(unix)]
    #[test]
    fn disk_size_counts_a_hard_linked_file_once() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        fs::create_dir_all(media.join("10")).unwrap();
        fs::create_dir_all(media.join("11")).unwrap();
        fs::write(media.join("10").join("a.bin"), [1u8; 100]).unwrap();
        fs::hard_link(
            media.join("10").join("a.bin"),
            media.join("11").join("a.bin"),
        )
        .unwrap();
        assert_eq!(disk_size(&media, &media), 100);
    }

    #[cfg(windows)]
    #[test]
    fn disk_size_counts_a_junctioned_chat_folder_once() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        let linked = dir.path().join("linked");
        let outside = dir.path().join("outside");
        fs::create_dir_all(media.join("10")).unwrap();
        fs::create_dir_all(&linked).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(media.join("10").join("a.bin"), [1u8; 100]).unwrap();
        fs::write(linked.join("b.bin"), [2u8; 200]).unwrap();
        fs::write(outside.join("c.bin"), [3u8; 400]).unwrap();
        folder_link(&linked, &media.join("44"));
        folder_link(&linked, &media.join("45"));
        folder_link(&outside, &media.join("avatars"));
        folder_link(&outside, &media.join("10").join("sub"));
        assert_eq!(disk_size(&media, &media), 300);
    }
}
