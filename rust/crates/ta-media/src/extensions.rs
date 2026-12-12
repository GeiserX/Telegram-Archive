//! Repair the old download finalizer's numeric suffix. Only a known clean
//! basename or the chat link's own basename can authorize a rename.
use crate::{
    MediaKey, MediaRow, StorageAction, WriteOutcome,
    atomic::{
        compute_file_hash, marker, place_copy, rename_new, swap_link, sync_dir, sync_parents,
    },
    layout::{
        SHARED, basename, entry, parent, read_shared_target, real_dir, relative_to, require_inside,
        resolve_stored_media_path,
    },
};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

pub const REPAIR_MARKER: &str = ".repaired-175-v2";

#[derive(Default, Debug, Eq, PartialEq)]
pub struct ExtensionReport {
    pub repaired: usize,
    pub deferred: usize,
    pub already_complete: bool,
    pub marker_written: bool,
}

pub fn is_corrupt_basename(name: &str, clean: &str) -> bool {
    let Some(tail) = name.strip_prefix(clean).and_then(|s| s.strip_prefix('.')) else {
        return false;
    };
    let Some((pid, task)) = tail.split_once('.') else {
        return false;
    };
    !pid.is_empty()
        && task.len() >= 4
        && pid.bytes().chain(task.bytes()).all(|c| c.is_ascii_digit())
}

fn adopt_or_publish(
    old: &Path,
    clean: &Path,
    preserve_aliases: bool,
    expected: Option<&str>,
) -> io::Result<bool> {
    let original = entry(old)?;
    if original.as_ref().is_some_and(|m| !m.is_file()) {
        return Ok(false);
    }
    if let Some(current) = entry(clean)? {
        if !current.is_file() {
            return Ok(false);
        }
        if expected.is_some() || original.is_some() {
            let digest = compute_file_hash(clean)?;
            // A missing original can mean an interrupted rename or an
            // unrelated clean file. A known mismatch must block the seal.
            if expected.is_some_and(|hash| hash != digest) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if original.is_some() && compute_file_hash(old)? != digest {
                return Ok(false);
            }
        }
    } else {
        if original.is_none() {
            return Ok(false);
        }
        if let Some(hash) = expected
            && compute_file_hash(old)? != hash
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if preserve_aliases {
            // Hash deduplication may have attached this very blob under arbitrary
            // chat names. Keep the old entry valid even across interrupted sweeps.
            place_copy(old, clean)?;
        } else {
            rename_new(old, clean)?;
        }
    }
    // A prior rename may have succeeded just before a failed directory sync.
    sync_parents(clean)?;
    Ok(true)
}

#[derive(Default)]
struct LinkRepairs {
    // Never let the orphan sweep retry a rejected row without its digest.
    failed: HashSet<PathBuf>,
    synced: HashSet<PathBuf>,
}

impl LinkRepairs {
    fn repair(&mut self, path: &Path, shared: &Path, expected: Option<&str>) -> io::Result<bool> {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        let dir = parent(path)?;
        let original = fs::read_link(path)?;
        let Some(target) = original.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        if target == name {
            // A prior swap may have succeeded just before a failed sync.
            // One flush covers all already-clean links in this directory.
            if self.synced.insert(dir.to_owned()) {
                sync_dir(dir)?;
            }
            return Ok(false);
        }
        if !is_corrupt_basename(target, name) {
            return Ok(false);
        }
        let Some(blob) = read_shared_target(path, shared)? else {
            return Ok(false);
        };
        let clean = blob.with_file_name(name);
        if !adopt_or_publish(&blob, &clean, true, expected)? {
            return Ok(false);
        }
        swap_link(path, &original, &relative_to(&clean, dir)?)?;
        sync_dir(dir)?;
        self.synced.insert(dir.to_owned());
        Ok(true)
    }
}

fn repair_row(
    root: &Path,
    shared: Option<&Path>,
    row: &MediaRow,
    links: &mut LinkRepairs,
    apply: &mut impl FnMut(&MediaKey, StorageAction) -> WriteOutcome,
) -> io::Result<bool> {
    let (Some(stored), Some(clean)) = (row.file_path.as_deref(), row.file_name.as_deref()) else {
        return Ok(false);
    };
    if basename(clean) != Some(clean) {
        return Ok(false);
    }
    let Some(path) = resolve_stored_media_path(root, stored) else {
        return Ok(false);
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(false);
    };
    if name != clean && !is_corrupt_basename(name, clean) {
        return Ok(false);
    }
    require_inside(root, parent(&path)?)?;
    if entry(&path)?.is_some_and(|m| m.is_symlink()) {
        return if name == clean
            && let Some(shared) = shared
        {
            let link = parent(&path)?.canonicalize()?.join(name);
            if links.failed.contains(&link) {
                return Ok(false);
            }
            links.repair(&link, shared, row.hash()).inspect_err(|_| {
                links.failed.insert(link);
            })
        } else {
            Ok(false)
        };
    }
    if name == clean {
        return Ok(false);
    }
    let dir = parent(&path)?;
    let shared_blob = if let Some(shared) = shared {
        real_dir(dir)?.starts_with(real_dir(shared)?)
    } else {
        // Without a shared root, only trust a direct, non-symlink chat folder.
        let chat = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.parse::<i64>().ok());
        if chat.is_none()
            || !dir.symlink_metadata()?.is_dir()
            || parent(dir)?.canonicalize()? != root.canonicalize()?
        {
            return Ok(false);
        }
        false
    };
    if !adopt_or_publish(&path, &path.with_file_name(clean), shared_blob, row.hash())? {
        return Ok(false);
    }
    // Preserve imported root-relative paths as well as absolute capture paths.
    match apply(
        &row.key,
        StorageAction::Repoint(stored.with_file_name(clean)),
    ) {
        WriteOutcome::Changed => Ok(true),
        WriteOutcome::Unchanged => Ok(false),
        WriteOutcome::Failed => Err(io::ErrorKind::Other.into()),
    }
}

fn scan_links(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut links = vec![];
    for item in fs::read_dir(dir)? {
        let item = item?;
        if item.file_type()?.is_symlink() {
            links.push(item.path());
        }
    }
    Ok(links)
}

impl ExtensionReport {
    fn count(&mut self, result: io::Result<bool>) {
        match result {
            Ok(true) => self.repaired += 1,
            Ok(false) => (),
            Err(_) => self.deferred += 1,
        }
    }

    fn sweep(&mut self, root: &Path, shared: &Path, repairs: &mut LinkRepairs) -> io::Result<()> {
        for dir in fs::read_dir(root.canonicalize()?)? {
            let dir = dir?;
            if dir.file_name() == SHARED || !dir.file_type()?.is_dir() {
                continue;
            }
            match scan_links(&dir.path()) {
                Ok(links) => {
                    for link in links {
                        if !repairs.failed.contains(&link) {
                            self.count(repairs.repair(&link, shared, None));
                        }
                    }
                }
                Err(_) => self.deferred += 1,
            }
        }
        Ok(())
    }
}

/// Run before writers start. Input is lazy and may report a database read
/// failure. The orphan sweep is independent and still runs after that failure.
pub fn repair_media_extensions<E>(
    root: &Path,
    rows: impl IntoIterator<Item = Result<MediaRow, E>>,
    mut apply: impl FnMut(&MediaKey, StorageAction) -> WriteOutcome,
) -> ExtensionReport {
    let mut report = ExtensionReport::default();
    if !root.is_dir() {
        return report;
    }
    let shared = root.join(SHARED);
    let seal = shared.join(REPAIR_MARKER);
    let available = match real_dir(&shared).and_then(|_| seal.try_exists()) {
        Ok(true) => {
            report.already_complete = true;
            return report;
        }
        Err(_) => {
            report.deferred += 1;
            None
        }
        Ok(false) => Some(shared.as_path()),
    };
    let mut links = LinkRepairs::default();
    for row in rows {
        let Ok(row) = row else {
            report.deferred += 1;
            break;
        };
        report.count(repair_row(root, available, &row, &mut links, &mut apply));
    }
    if let Some(shared) = available
        && report.sweep(root, shared, &mut links).is_err()
    {
        report.deferred += 1;
    }
    if report.deferred == 0 {
        match marker(&seal, b"media extension repair (#175) complete\n") {
            Ok(()) => report.marker_written = true,
            Err(_) => report.deferred += 1,
        }
    }
    report
}
