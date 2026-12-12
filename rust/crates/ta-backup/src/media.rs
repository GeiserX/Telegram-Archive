// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Archive, Client, Document, Error, Message, Result};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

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

pub(super) fn disk_size(root: &Path) -> u64 {
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            if kind.is_file() {
                Some(entry.metadata().ok()?.len())
            } else if kind.is_dir() {
                Some(disk_size(&entry.path()))
            } else {
                None
            }
        })
        .sum()
}

fn directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    if !path.symlink_metadata()?.is_dir() {
        return Err(Error::Storage);
    }
    Ok(())
}

fn inspect(path: &Path, base: &Path, minimum: u64) -> Result<Option<(String, i64)>> {
    let target = match path.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !target.starts_with(base) || !target.is_file() {
        return Err(Error::Storage);
    }
    let mut file = fs::File::open(target)?;
    if file.metadata()?.len() < minimum {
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
    Ok(Some((
        hex::encode(digest.finalize()),
        size.try_into().map_err(|_| Error::Storage)?,
    )))
}

fn link(path: &Path, shared: &Path, target: &Path) -> Result<()> {
    if path.canonicalize().is_ok_and(|p| p == target) {
        return Ok(());
    }
    let suffix = target.strip_prefix(shared).map_err(|_| Error::Storage)?;
    let relative = Path::new("../_shared").join(suffix);
    // Only move a dangling link into an existing managed shard. If a
    // competing writer replaced it, preserve that entry without clobbering.
    if let Ok(previous) = fs::read_link(path) {
        let parent = path.parent().ok_or(Error::Storage)?;
        let old = parent.join(&previous);
        if !old
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|dir| dir.starts_with(shared))
            || old.try_exists()?
        {
            return Err(Error::Storage);
        }
        let holding = tempfile::tempdir_in(parent)?;
        let moved = holding.path().join("link");
        fs::rename(path, &moved)?;
        if fs::read_link(&moved).ok().as_ref() != Some(&previous) {
            let _ = holding.keep();
            if fs::hard_link(&moved, path).is_ok() {
                fs::remove_file(&moved)?;
            }
            return Err(Error::Storage);
        }
    }
    #[cfg(unix)]
    if std::os::unix::fs::symlink(&relative, path).is_ok() {
        return Ok(());
    }
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(&relative, path).is_ok() {
        return Ok(());
    }
    let mut tmp = NamedTempFile::new_in(path.parent().ok_or(Error::Storage)?)?;
    std::io::copy(&mut fs::File::open(target)?, &mut tmp)?;
    tmp.persist_noclobber(path).map_err(|_| Error::Storage)?;
    Ok(())
}

struct Destination {
    path: PathBuf,
    name: String,
    shared: PathBuf,
}

impl Destination {
    fn new(root: &Path, chat: i64, name: String) -> Result<Self> {
        directory(root)?;
        let root = root.canonicalize()?;
        let folder = root.join(chat.to_string());
        let shared = root.join("_shared");
        directory(&folder)?;
        directory(&shared)?;
        Ok(Self {
            path: folder.join(&name),
            name,
            shared,
        })
    }

    fn existing(&self, size: u64) -> Result<Option<FileRecord>> {
        let root = self.shared.parent().ok_or(Error::Storage)?;
        if let Some((hash, size)) = inspect(&self.path, root, size)? {
            return Ok(Some(FileRecord {
                path: self.path.clone(),
                name: self.name.clone(),
                size,
                hash,
            }));
        }
        let mut folders = Vec::new();
        for entry in fs::read_dir(&self.shared)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.file_name().len() == 2 {
                folders.push(entry.path())
            }
        }
        folders.sort();
        folders.push(self.shared.clone());
        for folder in folders {
            let candidate = folder.join(&self.name);
            if let Some((hash, size)) = inspect(&candidate, &self.shared, size)? {
                link(&self.path, &self.shared, &candidate.canonicalize()?)?;
                return Ok(Some(FileRecord {
                    path: self.path.clone(),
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
        bytes: Vec<u8>,
        hash: String,
        duplicate: Option<String>,
    ) -> Result<FileRecord> {
        let size = bytes.len().try_into().map_err(|_| Error::Storage)?;
        let reuse = duplicate
            .and_then(|p| fs::canonicalize(p).ok())
            .filter(|p| p.starts_with(&self.shared))
            .filter(|p| matches!(inspect(p,&self.shared,0),Ok(Some((h,_))) if h==hash));
        let target = if let Some(target) = reuse {
            target
        } else {
            let folder = self.shared.join(&hash[..2]);
            directory(&folder)?;
            let target = folder.join(&self.name);
            let mut temp = NamedTempFile::new_in(folder)?;
            temp.write_all(&bytes)?;
            temp.as_file().sync_all()?;
            // Never replace an unrelated blob in a conflicting archive.
            if temp.persist_noclobber(&target).is_err()
                && !matches!(inspect(&target,&self.shared,0)?,Some((h,_)) if h==hash)
            {
                return Err(Error::Storage);
            }
            target
        };
        link(&self.path, &self.shared, &target)?;
        Ok(FileRecord {
            path: self.path,
            name: self.name,
            size,
            hash,
        })
    }
}

impl Archive {
    pub(super) async fn document(
        &self,
        client: &mut impl Client,
        chat: i64,
        message: &Message,
        tries: usize,
        stored_name: Option<&str>,
    ) -> Result<Option<FileRecord>> {
        let Some(doc) = &message.document else {
            return Ok(None);
        };
        // Fall back to the ID-scoped name when the stored one is unusable.
        let name = stored_name
            .filter(|name| stored(name, doc))
            .map_or_else(|| filename(doc), str::to_owned);
        let root = self.media.clone();
        let size = doc.size;
        let (dest, existing) = tokio::task::spawn_blocking(move || {
            let dest = Destination::new(&root, chat, name)?;
            let existing = dest.existing(size)?;
            Ok::<_, Error>((dest, existing))
        })
        .await
        .map_err(|_| Error::Storage)??;
        if existing.is_some() {
            return Ok(existing);
        }
        for _ in 0..tries {
            let bytes = client.download(chat, message.id, doc).await?;
            if (bytes.len() as u64) < doc.size {
                continue;
            }
            let hash = hex::encode(Sha256::digest(&bytes));
            let duplicate = self.duplicate(&hash).await?;
            let record = tokio::task::spawn_blocking(move || dest.publish(bytes, hash, duplicate))
                .await
                .map_err(|_| Error::Storage)??;
            return Ok(Some(record));
        }
        Err(Error::ShortDownload)
    }
}
