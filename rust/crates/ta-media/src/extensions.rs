//! Repair the old download finalizer's numeric suffix. Only a known clean
//! basename or the chat link's own basename can authorize a rename.
use crate::{
    MediaKey, MediaRow, StorageAction, WriteOutcome,
    atomic::{
        compute_file_hash, marker, place_copy, rename_new, swap_link, sync_dir, sync_parents,
    },
    layout::{
        SHARED, basename, entry, parent, read_shared_target, real_dir, relative_to,
        resolve_stored_media_path,
    },
};
use std::{
    collections::{HashMap, HashSet},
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
struct LinkRows {
    named: bool,
    expected: Option<String>,
    conflict: bool,
}

impl LinkRows {
    fn observe(&mut self, row: &MediaRow, name: &str) {
        // Even a row without a usable clean name can constrain a repair
        // authorized by another row or by the chat link's own basename.
        self.named |= row.file_name.as_deref() == Some(name) && basename(name) == Some(name);
        if let Some(hash) = row.hash() {
            if let Some(expected) = &self.expected {
                self.conflict |= expected != hash;
            } else {
                self.expected = Some(hash.to_owned());
            }
        }
    }

    fn repair(
        &self,
        path: &Path,
        shared: &Path,
        synced: &mut HashSet<PathBuf>,
    ) -> io::Result<bool> {
        if self.conflict {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let expected = self.expected.as_deref();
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
            // A clean name alone cannot verify the bytes on retry.
            if let Some(hash) = expected
                && let Some(blob) = read_shared_target(path, shared)?
            {
                // Migration can preserve a flat symlink inside the new shard.
                // Hash the resolved regular file only within managed storage.
                let real = blob.canonicalize()?;
                if !real.starts_with(real_dir(shared)?)
                    && !real.starts_with(real_dir(parent(shared)?)?)
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                if !real.metadata()?.is_file() || compute_file_hash(&real)? != hash {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            // One flush covers all already-clean links in this directory.
            if synced.insert(dir.to_owned()) {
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
        synced.insert(dir.to_owned());
        Ok(true)
    }
}

fn repair_file(
    root: &Path,
    shared: Option<&Path>,
    row: &MediaRow,
    path: &Path,
    stored: &Path,
    clean: &str,
    apply: &mut impl FnMut(&MediaKey, StorageAction) -> WriteOutcome,
) -> io::Result<bool> {
    let dir = parent(path)?;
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
    if !adopt_or_publish(path, &path.with_file_name(clean), shared_blob, row.hash())? {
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

    fn inspect_row(
        &mut self,
        root: &Path,
        shared: Option<&Path>,
        row: &MediaRow,
        links: &mut HashMap<PathBuf, LinkRows>,
        apply: &mut impl FnMut(&MediaKey, StorageAction) -> WriteOutcome,
    ) -> io::Result<()> {
        let Some(stored) = row.file_path.as_deref() else {
            return Ok(());
        };
        let Some(path) = resolve_stored_media_path(root, stored) else {
            return Ok(());
        };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Ok(());
        };
        let dir = parent(&path)?;
        // Absolute rows can belong to a different media tree. Only a known
        // outside parent is irrelevant. An I/O error still blocks the sweep.
        let physical = real_dir(dir)?;
        if !physical.starts_with(real_dir(root)?) {
            return Ok(());
        }
        if entry(&path)?.is_some_and(|m| m.is_symlink()) {
            if shared.is_some() {
                // Resolve directory aliases, never the final (possibly dangling) link.
                let link = physical.join(name);
                links.entry(link).or_default().observe(row, name);
            }
        } else if let Some(clean) = row.file_name.as_deref()
            && basename(clean) == Some(clean)
            && is_corrupt_basename(name, clean)
        {
            // The database callback can only repoint the current iterator row.
            self.count(repair_file(root, shared, row, &path, stored, clean, apply));
        }
        Ok(())
    }

    fn sweep(
        &mut self,
        root: &Path,
        shared: &Path,
        mut rows: HashMap<PathBuf, LinkRows>,
    ) -> io::Result<()> {
        let mut synced = HashSet::new();
        for dir in fs::read_dir(root.canonicalize()?)? {
            let dir = dir?;
            if dir.file_name() == SHARED || !dir.file_type()?.is_dir() {
                continue;
            }
            match scan_links(&dir.path()) {
                Ok(links) => {
                    for link in links {
                        // Only a link absent from the complete index is an orphan.
                        let group = rows.remove(&link).unwrap_or_default();
                        self.count(group.repair(&link, shared, &mut synced));
                    }
                }
                Err(_) => self.deferred += 1,
            }
        }
        // Explicit rows can also name links outside the one-level chat sweep.
        for (link, group) in rows {
            if group.named {
                self.count(group.repair(&link, shared, &mut synced));
            }
        }
        Ok(())
    }
}

/// Run before writers start. File repoints are synchronous with the current
/// row. Link repairs require a complete scan, including rows without a hash.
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
    let mut links = HashMap::new();
    let mut complete = true;
    for row in rows {
        let Ok(row) = row else {
            report.deferred += 1;
            return report;
        };
        if report
            .inspect_row(root, available, &row, &mut links, &mut apply)
            .is_err()
        {
            report.deferred += 1;
            complete = false;
        }
    }
    if complete
        && let Some(shared) = available
        && report.sweep(root, shared, links).is_err()
    {
        report.deferred += 1;
    }
    if report.deferred == 0 {
        match marker(&seal, b"media extension repair (#175) complete\n") {
            Ok(()) => report.marker_written = true,
            Err(e) => {
                ta_say::say!(
                    Error,
                    "repair_media_extensions",
                    "Failed to write repair marker (I/O error ({:?}))",
                    e.kind()
                );
                report.deferred += 1;
            }
        }
    }
    report
}
