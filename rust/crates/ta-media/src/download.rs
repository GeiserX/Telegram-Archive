//! Reuse, stage and publish a download. No database or network client is required.
use crate::{
    MediaRow,
    atomic::{
        Staged, compute_file_hash, link_relative, place_copy, replace_prefix, staged_link,
        swap_file, sync_parents,
    },
    layout::{
        SHARED, basename, entry, find_shared_blob, get_shared_file_path, parent,
        read_shared_target, require_inside,
    },
};
use std::{
    io,
    path::{Path, PathBuf},
};
use thiserror::Error;

#[derive(Clone, Copy, Debug)]
pub enum DeclaredSize<'a> {
    Document(u64),
    /// Include all cumulative sizes of progressive renditions.
    Photo {
        sizes: &'a [u64],
        has_video: bool,
    },
    Unknown,
}

impl DeclaredSize<'_> {
    pub fn minimum(self) -> Option<u64> {
        match self {
            Self::Document(n) => Some(n),
            Self::Photo {
                sizes,
                has_video: false,
            } => sizes.iter().copied().max(),
            _ => None,
        }
        .filter(|n| *n > 0)
    }
}

pub struct Download<'a> {
    pub account_id: i64,
    pub chat_id: i64,
    pub name: &'a str,
    pub declared: DeclaredSize<'a>,
    pub deduplicate: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Publication {
    Existing,
    /// Retained for API compatibility. A basename alone cannot establish identity.
    ReusedName,
    ReusedHash,
    Published,
    RestoredTarget,
    Extended,
    KeptBeside,
}

#[derive(Debug, Eq, PartialEq)]
pub struct StoredFile {
    pub path: PathBuf,
    pub shared: Option<PathBuf>,
    pub content_hash: Option<String>,
    pub size: u64,
    pub publication: Publication,
}

#[derive(Debug, Eq, PartialEq)]
pub enum DownloadOutcome {
    Stored(StoredFile),
    /// A foreign link, unreachable managed target or non-file. Do not mark downloaded.
    Kept,
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("download stopped at {actual} of {declared} bytes")]
    Short { actual: u64, declared: u64 },
    #[error("cannot preserve divergent content without a digest")]
    MissingHash,
    #[error("media I/O failed ({0:?})")]
    Io(io::ErrorKind),
    #[error(transparent)]
    Denied(ta_files::Denied),
}

impl From<io::Error> for DownloadError {
    fn from(e: io::Error) -> Self {
        ta_files::Denied::of(&e).map_or(Self::Io(e.kind()), Self::Denied)
    }
}

pub use crate::layout::kept_beside_name;

/// Only a downloaded, same-account reference to a verified shared blob qualifies.
/// This is intentionally narrower than integrity repair's cross-account search.
pub fn deduplicate_shared_file(
    shared: &Path,
    account_id: i64,
    digest: &str,
    row: &MediaRow,
) -> Option<PathBuf> {
    if row.key.account_id != account_id || !row.downloaded || row.hash()? != digest {
        return None;
    }
    shared_blob(shared, row.file_name.as_deref()?, digest)
}

fn shared_blob(shared: &Path, name: &str, digest: &str) -> Option<PathBuf> {
    let blob = find_shared_blob(shared, name, digest)?;
    // A link inside the shared store gives its regular file, so a chat
    // entry never links to a link.
    let real = blob.canonicalize().ok()?;
    let inside = real.strip_prefix(shared.canonicalize().ok()?).ok()?;
    // Name it below `shared` as the caller spells it, as a new blob is
    // named. The resolved form differs through a linked folder, and on
    // Windows (`\\?\C:\...`, long names for 8.3 ones).
    real.is_file().then(|| shared.join(inside))
}

fn stored(
    path: PathBuf,
    shared: Option<PathBuf>,
    hash: Option<String>,
    publication: Publication,
) -> Result<DownloadOutcome, DownloadError> {
    let metadata = path.metadata()?;
    if !metadata.is_file() {
        return Ok(DownloadOutcome::Kept);
    }
    Ok(DownloadOutcome::Stored(StoredFile {
        size: metadata.len(),
        path,
        shared,
        content_hash: hash,
        publication,
    }))
}

fn accept_identical(result: io::Result<()>, dest: &Path, hash: Option<&str>) -> io::Result<()> {
    match result {
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && hash.is_some()
                && compute_file_hash(dest).ok().as_deref() == hash =>
        {
            // The winner may have published just before its directory sync failed.
            sync_parents(dest)
        }
        other => other.map_err(|e| ta_files::denied(dest.parent().unwrap_or(dest), e)),
    }
}

/// Move the complete file of a chat folder to the shared store and leave a
/// link, as a new download with deduplication does. `names` gives the names
/// that an equal shared file can have. On an error the file stays as it is,
/// for example on a disk without links.
pub fn share(
    root: &Path,
    path: &Path,
    names: impl FnOnce(&str) -> Vec<String>,
) -> Result<(), DownloadError> {
    let seen = path.symlink_metadata()?;
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    if !seen.is_file() {
        return Ok(());
    }
    let shared = std::path::absolute(root)?.join(SHARED);
    let hash = compute_file_hash(path)?;
    let known = names(&hash)
        .iter()
        .find_map(|name| shared_blob(&shared, name, &hash));
    let target = match known {
        Some(target) => target,
        None => get_shared_file_path(&shared, name, Some(&hash))
            .ok_or(DownloadError::Io(io::ErrorKind::InvalidInput))?,
    };
    require_inside(&shared, parent(&target)?)?;
    let link = staged_link(&target, parent(path)?)?;
    accept_identical(place_copy(path, &target), &target, Some(&hash))?;
    // If this fails, the shared copy stays: another file can link to it by now.
    Ok(swap_file(path, &seen, link)?)
}

fn attach(
    source: &Path,
    chat: &Path,
    missing: Option<&Path>,
    hash: Option<&str>,
) -> io::Result<()> {
    if let Some(target) = missing {
        if source != target {
            accept_identical(place_copy(source, target), target, hash)?;
        }
        return Ok(());
    }
    accept_identical(link_relative(source, chat, true), chat, hash)
}

/// The transfer writes to the requested private path or returns a different
/// output in that same private directory. All leftovers are discarded on drop.
/// The lookup receives (account, SHA-256) only for a new shared download.
pub fn store_download(
    root: &Path,
    request: Download<'_>,
    transfer: impl FnOnce(&Path) -> io::Result<Option<PathBuf>>,
    lookup: impl FnOnce(i64, &str) -> Option<MediaRow>,
) -> Result<DownloadOutcome, DownloadError> {
    if basename(request.name) != Some(request.name) {
        return Err(DownloadError::Io(io::ErrorKind::InvalidInput));
    }
    let root = std::path::absolute(root)?;
    let chat = root.join(request.chat_id.to_string());
    let shared = root.join(SHARED);
    // A chat folder may be a link to another disk, as 9.x allows: it writes
    // through it (telegram_backup.py:5401-5406). Only _shared stays confined.
    let path = chat.join(request.name);
    let minimum = request.declared.minimum().unwrap_or(0);
    let mut missing = None;
    let mut short = None;

    if let Some(meta) = entry(&path).map_err(|e| ta_files::denied(&chat, e))? {
        let target = if meta.is_symlink() {
            let Some(target) =
                read_shared_target(&path, &shared).map_err(|e| ta_files::denied(&shared, e))?
            else {
                return Ok(DownloadOutcome::Kept);
            };
            Some(target)
        } else {
            None
        };
        let real = target.as_deref().unwrap_or(&path);
        match entry(real).map_err(|e| ta_files::denied(real.parent().unwrap_or(real), e))? {
            None => missing = target,
            Some(entry) => {
                let Ok(file) = real.metadata() else {
                    return Ok(DownloadOutcome::Kept);
                };
                if !file.is_file() {
                    return Ok(DownloadOutcome::Kept);
                }
                if file.len() >= minimum {
                    sync_parents(&path)?;
                    let hash = compute_file_hash(&path).ok();
                    return stored(path, target, hash, Publication::Existing);
                }
                if !entry.is_file() {
                    return Ok(DownloadOutcome::Kept);
                }
                short = Some(real.to_owned());
            }
        }
    }

    // Only the requested chat entry can identify a managed target here.
    // Unrelated shared names are resolved after transfer using the digest.
    let dir = if request.deduplicate { &shared } else { &chat };
    let tmp = Staged::receive(dir, transfer).map_err(|e| ta_files::denied(dir, e))?;
    let actual = tmp.path.metadata()?.len();
    if actual < minimum {
        return Err(DownloadError::Short {
            actual,
            declared: minimum,
        });
    }
    let hash = compute_file_hash(&tmp.path).ok();
    let canonical = if request.deduplicate {
        hash.as_deref().and_then(|digest| {
            let row = lookup(request.account_id, digest)?;
            deduplicate_shared_file(&shared, request.account_id, digest, &row)
        })
    } else {
        None
    };

    let mut name = request.name.to_owned();
    let mut dest = path.clone();
    let mut action = if canonical.is_some() {
        Publication::ReusedHash
    } else {
        Publication::Published
    };
    if let Some(old) = &short {
        // Heal the original name first. A separate, conflicting shard
        // must not prevent every alias of this target from being repaired.
        match accept_identical(
            replace_prefix(old, &tmp.path, minimum),
            old,
            hash.as_deref(),
        ) {
            Ok(()) => action = Publication::Extended,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                name = kept_beside_name(&name, hash.as_deref().ok_or(DownloadError::MissingHash)?)
                    .ok_or(DownloadError::MissingHash)?;
                dest = chat.join(&name);
                action = Publication::KeptBeside;
                short = None;
                missing = None;
            }
            Err(e) => return Err(e.into()),
        }
    } else if missing.is_some() {
        action = Publication::RestoredTarget;
    }

    let mut blob = None;
    if request.deduplicate {
        let published = if let Some(canonical) = canonical {
            sync_parents(&canonical)?;
            canonical
        } else {
            let out = get_shared_file_path(&shared, &name, hash.as_deref())
                .ok_or(DownloadError::Io(io::ErrorKind::InvalidInput))?;
            require_inside(&shared, parent(&out)?)?;
            // A previous repair can have hardlinked the old target and the
            // bucket entry. Check each name before replacing it independently.
            let result = if short.as_ref() == Some(&out) {
                Ok(())
            } else if short.is_some()
                && entry(&out)?.is_some_and(|m| m.is_file() && m.len() < minimum)
            {
                replace_prefix(&out, &tmp.path, minimum)
            } else {
                place_copy(&tmp.path, &out)
            };
            match accept_identical(result, &out, hash.as_deref()) {
                Ok(()) => out,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if let Some(healed) = &short {
                        if *healed == path {
                            return stored(dest, None, hash, action);
                        }
                        healed.clone()
                    } else {
                        // Distinct digests can share a two-digit bucket and a basename.
                        let digest = hash.as_deref().ok_or(DownloadError::MissingHash)?;
                        let alternate = out.with_file_name(
                            kept_beside_name(&name, digest).ok_or(DownloadError::MissingHash)?,
                        );
                        accept_identical(
                            place_copy(&tmp.path, &alternate),
                            &alternate,
                            Some(digest),
                        )?;
                        alternate
                    }
                }
                Err(e) => return Err(e.into()),
            }
        };
        if short.is_none() {
            attach(&published, &dest, missing.as_deref(), hash.as_deref())?;
        }
        blob = Some(published);
    } else if short.is_none() {
        let target = missing.as_ref().unwrap_or(&dest);
        accept_identical(place_copy(&tmp.path, target), target, hash.as_deref())?;
    }
    stored(dest, blob, hash, action)
}
