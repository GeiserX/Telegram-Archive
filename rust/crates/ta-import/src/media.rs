//! Storage ids are opaque. Resolve a viewer key against an already selected
//! account and chat, and never infer either from an export path or media id.
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::{ChatKey, Result, Storage};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Media {
    pub id: String,
    pub message_id: i64,
    pub kind: String,
    pub file_name: String,
    pub file_path: String,
    pub file_size: u64,
    pub mime_type: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub duration: Option<u64>,
    pub downloaded: bool,
    pub download_date: Option<DateTime>,
    /// The archive's hash of the stored bytes, as read. Import never sets
    /// it; a refresh uses it to find the file version it verified.
    pub content_hash: Option<String>,
}

impl Media {
    pub fn viewer_key(&self) -> Option<String> {
        (!self.kind.is_empty()).then(|| format!("{}_{}", self.message_id, self.kind))
    }

    pub fn reusable(&self, root: &Path) -> bool {
        self.downloaded
            && resolve_stored_media_path(root, &self.file_path)
                .and_then(|path| path.metadata().ok())
                .is_some_and(|m| m.is_file() && m.len() == self.file_size)
    }
}

fn preferred(rows: impl Iterator<Item = Media>) -> Option<Media> {
    rows.min_by(|a, b| {
        b.downloaded
            .cmp(&a.downloaded)
            .then_with(|| a.id.cmp(&b.id))
    })
}

pub fn lookup(db: &mut impl Storage, key: ChatKey, viewer_key: &str) -> Result<Option<Media>> {
    let Some((message, kind)) = viewer_key.split_once('_') else {
        return Ok(None);
    };
    let Ok(id) = message.parse::<i64>() else {
        return Ok(None);
    };
    if kind.is_empty() {
        return Ok(None);
    }
    Ok(preferred(
        db.media_rows(key, id)?
            .into_iter()
            .filter(|row| row.kind == kind),
    ))
}

/// Reuse the row selected by the gallery, correcting the classification in
/// place. Call [`Media::reusable`] before relying on its bytes.
pub fn reconcile(
    db: &mut impl Storage,
    key: ChatKey,
    id: i64,
    kind: &str,
) -> Result<Option<Media>> {
    let mut selected = preferred(db.media_rows(key, id)?.into_iter());
    if let Some(row) = &mut selected
        && row.kind != kind
    {
        row.kind = kind.to_owned();
        db.upsert_media(key, row.clone())?;
    }
    Ok(selected)
}

pub fn detect_media(msg: &Value) -> Option<(&'static str, &str, &str)> {
    fn basename(s: &str) -> &str {
        s.rsplit(['/', '\\']).next().unwrap_or_default()
    }
    if let Some(photo) = msg["photo"].as_str().filter(|s| !s.is_empty()) {
        return Some(("photo", photo, basename(photo)));
    }
    let path = msg["file"].as_str().filter(|s| !s.is_empty())?;
    let name = msg["file_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| basename(path));
    let kind = match msg["media_type"].as_str() {
        Some("animation") => "animation",
        Some("video_file") => "video",
        Some("video_message") => "video_note",
        Some("voice_message") => "voice",
        Some("audio_file") => "audio",
        Some("sticker") => "sticker",
        _ => "document",
    };
    Some((kind, path, name))
}

pub fn sanitize_media_filename(original: &str) -> String {
    let name = original
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .replace(|c: char| c < ' ' || "<>:\"|?*".contains(c), "_");
    let name = name.trim_end_matches(['.', ' ']);
    let device = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || device
            .strip_prefix("COM")
            .or_else(|| device.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n));
    if reserved || name.is_empty() {
        format!("_{name}")
    } else {
        name.to_owned()
    }
}

pub fn build_media_filename(id: &str, original: &str, max_bytes: usize) -> String {
    let id = id.replace(['/', '\\'], "_");
    let name = sanitize_media_filename(original);
    let (stem, ext) = name
        .rfind('.')
        .filter(|&i| name.len() - i <= 16 && !name[..i].trim_matches('.').is_empty())
        .map(|i| name.split_at(i))
        .unwrap_or((&name, ""));
    // Reserve room for the archive's temporary download suffix.
    let budget = max_bytes.saturating_sub(40 + id.len() + 1 + ext.len());
    let stem = &stem[..stem.floor_char_boundary(budget)];
    let stem = if ext.is_empty() {
        stem.trim_end_matches(['.', ' '])
    } else {
        stem
    };
    if !stem.is_empty() {
        return format!("{id}_{stem}{ext}");
    }
    let hash = hex::encode(Sha1::digest(name.as_bytes()));
    let fallback = format!("{id}_{}{ext}", &hash[..8]);
    if fallback.len() <= max_bytes {
        fallback
    } else if id.len() + ext.len() <= max_bytes {
        format!("{id}{ext}")
    } else {
        id
    }
}

fn relative(path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path.replace('\\', "/"));
    if path.as_os_str().is_empty()
        || path.to_str()?.as_bytes().get(1) == Some(&b':')
        || !path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    Some(path)
}

/// Existing archive rows may hold absolute sweep paths. Never apply this
/// helper to an export reference, which must always be relative.
pub fn resolve_stored_media_path(root: &Path, path: &str) -> Option<PathBuf> {
    if Path::new(path).is_absolute() {
        return Some(path.into());
    }
    Some(std::path::absolute(root).ok()?.join(relative(path)?))
}

#[cfg(unix)]
fn open_child(dir: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    Ok(openat(dir, name, flags, Mode::empty())?.into())
}

pub(crate) fn open_export(root: &Path, path: &str) -> io::Result<File> {
    let path = relative(path).ok_or(io::ErrorKind::InvalidInput)?;
    #[cfg(unix)]
    let file = {
        let mut file = File::open(root)?;
        for part in &path {
            file = open_child(&file, part)?;
        }
        file
    };
    #[cfg(not(unix))]
    let file = {
        let mut candidate = root.to_path_buf();
        for part in &path {
            candidate.push(part);
            if candidate.symlink_metadata()?.is_symlink() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
        File::open(candidate)?
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Saved,
    Skipped,
    Retry,
}

fn broken(error: &io::Error) {
    ta_say::say!(
        Warn,
        "telegram_import",
        "Skipping imported media after a filesystem error (I/O error ({:?}))",
        error.kind()
    );
}

fn directory(key: ChatKey) -> String {
    // Keep a single component so publication can open it without following
    // any intermediate symlinks. Opaque IDs and display names stay stable.
    if key.account_id == crate::DEFAULT_ACCOUNT_ID {
        key.chat_id.to_string()
    } else {
        format!("account_{}_{}", key.account_id, key.chat_id)
    }
}

/// A size or duration the archive can store, which is at most i32::MAX.
/// Anything larger is left out, and the attachment still imports.
fn stored(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| i32::try_from(*n).is_ok())
}

pub(crate) struct Pending {
    max: usize,
    source: String,
    pub(crate) row: Media,
}

impl Pending {
    pub fn new(key: ChatKey, id: i64, msg: &Value, max: usize) -> Option<Self> {
        let (kind, source, original) = detect_media(msg)?;
        let storage_id = format!("import_{}_{id}", key.chat_id);
        let name = build_media_filename(&storage_id, original, max);
        let row = Media {
            id: storage_id,
            message_id: id,
            kind: kind.into(),
            file_path: format!("{}/{name}", directory(key)),
            file_name: name,
            file_size: 0,
            mime_type: msg["mime_type"].as_str().map(str::to_owned),
            width: stored(&msg["width"]),
            height: stored(&msg["height"]),
            duration: stored(&msg["duration_seconds"]),
            downloaded: true,
            download_date: None,
            content_hash: None,
        };
        Some(Self {
            max,
            source: source.into(),
            row,
        })
    }

    pub fn save(
        mut self,
        db: &mut impl Storage,
        key: ChatKey,
        export: &Path,
        root: &Path,
        dry_run: bool,
    ) -> Result<Outcome> {
        // The archived row as read, when its file was reusable then.
        let mut seen = None;
        let mut unclaimed = false;
        if !dry_run {
            let rows = db.media_rows(key, self.row.message_id)?;
            unclaimed = rows.is_empty();
            if rows.iter().any(|m| m.id != self.row.id) {
                return Ok(Outcome::Skipped);
            }
            if let Some(existing) = rows.first() {
                // A sweep may have adopted and reclassified this opaque id.
                let reusable = existing.reusable(root);
                if reusable
                    && (existing.kind != self.row.kind || existing.file_path != self.row.file_path)
                {
                    return Ok(Outcome::Saved);
                }
                self.row.kind.clone_from(&existing.kind);
                self.row.content_hash.clone_from(&existing.content_hash);
                // An earlier run recovered next to an unowned prefix. Put a
                // lost copy back at that recorded path, never the prefix's.
                let (name, path) = self.recovered(key);
                if !reusable && existing.file_path == path {
                    self.row.file_path = path;
                    self.row.file_name = name;
                }
                if reusable {
                    seen = Some(existing.clone());
                }
            }
        }
        let mut input = match open_export(export, &self.source) {
            Ok(file) => file,
            Err(err) => {
                // Desktop emits parenthesized notices for omitted files.
                // Unsafe references and notices are not missing attachments.
                let notice = self.source.starts_with("(File ") && self.source.ends_with(')');
                ta_say::say!(
                    Warn,
                    "telegram_import",
                    "Skipping imported media outside the export root or missing from the export"
                );
                let retry = matches!(
                    err.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::Interrupted
                );
                return Ok(if retry && !notice {
                    Outcome::Retry
                } else {
                    Outcome::Skipped
                });
            }
        };
        let metadata = match input.metadata() {
            Ok(metadata) => metadata,
            Err(e) => {
                broken(&e);
                return Ok(Outcome::Retry);
            }
        };
        self.row.file_size = metadata.len();
        let dir = root.join(directory(key));
        if dir.is_symlink() || dir.join(&self.row.file_name).is_symlink() {
            ta_say::say!(
                Warn,
                "telegram_import",
                "Skipping imported media with an unsafe destination"
            );
            return Ok(Outcome::Skipped);
        }
        if dry_run {
            return Ok(Outcome::Saved);
        }
        if self.row.kind == "photo"
            && self.row.width.is_none()
            && self.row.height.is_none()
            && let Some((w, h)) = header_size(&input)
        {
            self.row.width = Some(w);
            self.row.height = Some(h);
        }
        // A killed Python copy can leave a prefix at the final path before
        // there is any row. Never overwrite or delete an unowned file, even
        // when its contents match. Use a deterministic sibling for recovery.
        if unclaimed && interrupted_copy(&mut input, root, &self.row) {
            (self.row.file_name, self.row.file_path) = self.recovered(key);
        }
        let created = match copy_media(&mut input, root, &dir, &self.row) {
            Ok(created) => {
                // Only now: a staged file with an old date looks abandoned.
                if let (Some(file), Ok(date)) = (&created, metadata.modified()) {
                    let _ = file.set_modified(date);
                }
                created
            }
            Err(e) => {
                broken(&e);
                return Ok(Outcome::Retry);
            }
        };
        self.row.download_date = Some(TimeZone::UTC.to_datetime(Timestamp::now()));
        self.publish(db, key, root, &dir, seen, created)
    }

    fn publish(
        mut self,
        db: &mut impl Storage,
        key: ChatKey,
        root: &Path,
        dir: &Path,
        seen: Option<Media>,
        created: Option<File>,
    ) -> Result<Outcome> {
        // A verified replay of the archived file only refreshes metadata.
        if seen.is_some() && created.is_none() {
            return Ok(if db.refresh_media(key, self.row)? {
                Outcome::Saved
            } else {
                Outcome::Skipped
            });
        }
        // New bytes: the archive's old hash does not describe them.
        self.row.content_hash = None;
        // A new link at a path that was reusable when read replaces the
        // old bytes only if the row is still the one read: cleanup may
        // have removed both. A storage error can mean the commit
        // succeeded. Only undo a definite loss, and never unlink a file
        // the winner adopted.
        let published = match &seen {
            Some(seen) => db.replace_media(key, seen, self.row.clone())?,
            None => db.publish_media(key, self.row.clone())?,
        };
        if published {
            return Ok(Outcome::Saved);
        }
        if let Some(file) = created
            && !db.media_rows(key, self.row.message_id)?.iter().any(|m| {
                m.id != self.row.id
                    && resolve_stored_media_path(root, &m.file_path)
                        == resolve_stored_media_path(root, &self.row.file_path)
            })
            && let Err(err) = remove_created(&file, dir, &self.row.file_name)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err.into());
        }
        Ok(Outcome::Skipped)
    }
}

impl Pending {
    /// The sibling used when an unowned prefix holds the canonical path.
    /// The prefix goes before the ID, where cutting the stem to the byte
    /// budget cannot remove it. The media row keeps its ID.
    fn recovered(&self, key: ChatKey) -> (String, String) {
        let name = build_media_filename(
            &format!("recovered_{}", self.row.id),
            &self.row.file_name,
            self.max,
        );
        let path = format!("{}/{name}", directory(key));
        (name, path)
    }
}

fn interrupted_copy(input: &mut File, root: &Path, row: &Media) -> bool {
    let Ok(existing) = open_export(root, &row.file_path) else {
        return false;
    };
    let Ok(meta) = existing.metadata() else {
        return false;
    };
    meta.len() < row.file_size
        && input.rewind().is_ok()
        && verify_media(input.take(meta.len()), existing, meta.len()).is_ok()
}

const STAGING_PREFIX: &str = ".ta-import-v1-";
const RANDOM_BYTES: usize = 20;

/// A killed process cannot run NamedTempFile's destructor. Only collect this
/// importer's reserved names after a full day and with an exclusive lock.
/// Other temporary files and filesystems without locks are left alone.
pub(crate) fn collect_stale_copies(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(id) = name
            .strip_prefix(STAGING_PREFIX)
            .and_then(|s| s.strip_suffix(".part"))
        else {
            continue;
        };
        if id.len() != RANDOM_BYTES || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let Ok(file) = open_export(root, name) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        if let Ok(modified) = file.metadata().and_then(|m| m.modified())
            && modified.elapsed().is_ok_and(|age| age.as_secs() >= 86400)
            && root.parent().is_some()
            && root.file_name().is_some()
        {
            let _ = remove_created(&file, root, name);
        }
    }
}

// Publish only complete files. A crash between publication and the row
// upsert leaves an intact file that can be verified on the next replay.
// Return an open handle only for a new link, never for verified reuse.
fn copy_media(input: &mut File, root: &Path, dir: &Path, row: &Media) -> io::Result<Option<File>> {
    fs::create_dir_all(dir)?;
    if dir.is_symlink() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    input.rewind()?;
    // On replay refresh metadata only after verifying the existing file.
    // Avoid staging a second copy of a potentially large attachment.
    match open_export(root, &row.file_path) {
        Ok(existing) => return verify_media(input, existing, row.file_size).map(|()| None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut tmp = ta_files::builder()
        .prefix(STAGING_PREFIX)
        .rand_bytes(RANDOM_BYTES)
        .suffix(".part")
        .tempfile_in(root)?;
    // Where locking is unavailable, collection also refuses to unlink.
    let _ = tmp.as_file().try_lock();
    if io::copy(input, &mut tmp)? != row.file_size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    let folder = open_child(&File::open(root)?, dir.file_name().unwrap())?;
    #[cfg(unix)]
    let linked: io::Result<()> = {
        use rustix::fs::{AtFlags, CWD, linkat};
        linkat(CWD, tmp.path(), &folder, &row.file_name, AtFlags::empty()).map_err(Into::into)
    };
    #[cfg(not(unix))]
    let to = dir.join(&row.file_name);
    #[cfg(not(unix))]
    let linked = fs::hard_link(tmp.path(), &to);
    match linked {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) if ta_files::refused(&e) => {
            // Windows and some network shares do not rename an open file. Its
            // lock ends here too: a collector leaves a file of today alone.
            let staged = tmp.into_temp_path();
            #[cfg(unix)]
            let moved =
                ta_files::rename_new_at(rustix::fs::CWD, &staged, &folder, row.file_name.as_ref());
            #[cfg(not(unix))]
            let moved = ta_files::rename_new(&staged, &to);
            return match moved {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let existing = open_export(root, &row.file_path)?;
                    verify_media(File::open(&staged)?, existing, row.file_size).map(|()| None)
                }
                moved => {
                    moved?;
                    #[cfg(unix)]
                    let created = open_export(root, &row.file_path);
                    // Windows sets a date only through a writable handle.
                    #[cfg(not(unix))]
                    let created = File::options().read(true).write(true).open(&to);
                    created.map(Some)
                }
            };
        }
        linked => return linked.map(|()| Some(tmp.into_file())),
    }
    let existing = open_export(root, &row.file_path)?;
    tmp.rewind()?;
    verify_media(tmp.as_file_mut(), existing, row.file_size).map(|()| None)
}

#[cfg(unix)]
fn remove_created(file: &File, dir: &Path, name: &str) -> io::Result<()> {
    use rustix::fs::{AtFlags, fstat, statat, unlinkat};
    let folder = open_child(
        &File::open(dir.parent().unwrap())?,
        dir.file_name().unwrap(),
    )?;
    let created = fstat(file)?;
    let current = statat(&folder, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if (created.st_dev, created.st_ino) == (current.st_dev, current.st_ino) {
        unlinkat(&folder, name, AtFlags::empty())?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn remove_created(file: &File, dir: &Path, name: &str) -> io::Result<()> {
    let path = dir.join(name);
    let created = file.metadata()?;
    let current = path.symlink_metadata()?;
    if !dir.is_symlink()
        && current.is_file()
        && current.len() == created.len()
        && current.created()? == created.created()?
        && current.modified()? == created.modified()?
    {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn verify_media(mut input: impl Read, mut existing: File, size: u64) -> io::Result<()> {
    if existing.metadata()?.len() != size {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let mut buf = [0; 8192];
    let mut other = [0; 8192];
    let mut compared = 0;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return if compared == size {
                Ok(())
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        existing.read_exact(&mut other[..n])?;
        if buf[..n] != other[..n] {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        compared += n as u64;
    }
}

// Read a bounded prefix only. A missing or unknown header is not a copy error.
fn header_size(file: &File) -> Option<(u64, u64)> {
    let mut data = Vec::new();
    file.take(256 * 1024).read_to_end(&mut data).ok()?;
    let be16 = |i| u16::from_be_bytes([data[i], data[i + 1]]) as u64;
    if data.starts_with(b"\x89PNG\r\n\x1a\n") && data.len() >= 24 && &data[12..16] == b"IHDR" {
        return Some((
            u32::from_be_bytes(data[16..20].try_into().ok()?) as u64,
            u32::from_be_bytes(data[20..24].try_into().ok()?) as u64,
        ));
    }
    if data.starts_with(b"GIF8") && data.len() >= 10 {
        return Some((
            u16::from_le_bytes([data[6], data[7]]) as u64,
            u16::from_le_bytes([data[8], data[9]]) as u64,
        ));
    }
    if data.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        while i + 9 <= data.len() && data[i] == 0xff {
            match data[i + 1] {
                0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                    return Some((be16(i + 7), be16(i + 5)));
                }
                0xda | 0xd9 => break,
                0xff => i += 1,
                _ => i += 2 + be16(i + 2) as usize,
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryStore;

    #[test]
    fn a_new_link_over_a_row_removed_since_it_was_read_is_undone() {
        // Cleanup removed the row and its file after the import read the
        // row as reusable, so the copy made a new link at the same path.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let key = ChatKey {
            account_id: 2,
            chat_id: -5,
        };
        let msg = serde_json::json!({"file": "item.bin"});
        let pending = Pending::new(key, 3, &msg, 143).unwrap();
        let dir = root.join(directory(key));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(&pending.row.file_name);
        fs::write(&path, b"bytes").unwrap();
        let created = File::open(&path).unwrap();
        let seen = Media {
            file_size: 5,
            content_hash: Some("old".into()),
            ..pending.row.clone()
        };
        let mut db = MemoryStore::default();
        let outcome = pending
            .publish(&mut db, key, root, &dir, Some(seen), Some(created))
            .unwrap();
        assert!(outcome == Outcome::Skipped);
        assert!(db.media.is_empty());
        assert!(!path.exists());
    }
}
