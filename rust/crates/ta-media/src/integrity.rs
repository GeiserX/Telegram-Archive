//! Offline row inspection and recovery. Only a definite absence under a
//! visible mount is evidence that a new download is required.
use crate::{
    MediaKey, MediaRow, StorageAction, WriteOutcome,
    atomic::{compute_file_hash, hash_file, link_relative, place_copy, sync_dir, sync_parents},
    headers::{CutShort, cut_short_state, image_header_size_from_file},
    layout::{
        SHARED, basename, broken_shared_link_target, chat_folder_alternates, entry, parent,
        require_inside, resolve_shared_file_path, resolve_stored_media_path, shared_candidates,
    },
};
use std::{
    collections::HashSet,
    fs,
    io::{self, Seek},
    path::{Path, PathBuf},
};

pub const BATCH_SIZE: usize = 500;
pub const TWIN_LIMIT: usize = 20;

pub fn visible_media_root(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root).ok()?.next()?.ok()?;
    root.canonicalize().ok()
}

/// Pass the canonical root returned by visible_media_root.
pub fn missing_under_root(path: &Path, root: &Path) -> bool {
    path.metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && path
            .parent()
            .is_some_and(|p| p.is_dir() && p.canonicalize().is_ok_and(|p| p.starts_with(root)))
}

fn row_path(root: &Path, row: &MediaRow) -> Option<PathBuf> {
    resolve_stored_media_path(root, row.file_path.as_deref()?)
}

pub fn file_in_place(root: &Path, row: &MediaRow) -> bool {
    if row.is_placeholder() || row.skip_reason.as_ref().is_some_and(|s| !s.is_empty()) {
        return false;
    }
    let Some(path) = row_path(root, row) else {
        return false;
    };
    let Ok(m) = path.metadata() else {
        return false;
    };
    if !m.is_file() || m.len() == 0 || cut_short_state(&path) == Some(CutShort::Truncated) {
        return false;
    }
    if let Some(hash) = row.hash() {
        return compute_file_hash(&path).is_ok_and(|h| h == hash);
    }
    row.file_size
        .is_none_or(|size| size == 0 || m.len().abs_diff(size) <= size / 100)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Inspection {
    Placeholder,
    Present(PathBuf),
    Kept,
    Missing {
        path: Option<PathBuf>,
        broken_link: bool,
    },
    Restorable(Restore),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Restore {
    pub path: PathBuf,
    pub target: PathBuf,
    pub source: PathBuf,
    pub broken_link: bool,
}

fn matches_copy(row: &MediaRow, name: &str, candidate: &Path) -> bool {
    let Ok(meta) = candidate.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    // An empty file is damage, even when the stored digest records it.
    // It can stand in only for an attachment known to be empty.
    if meta.len() == 0 && row.file_size != Some(0) {
        return false;
    }
    if let Some(hash) = row.hash() {
        return compute_file_hash(candidate).is_ok_and(|h| h == hash);
    }
    name.bytes().take_while(u8::is_ascii_digit).count() >= 12
        && meta.len() > 0
        && row.file_size.is_none_or(|n| n == 0 || meta.len() == n)
}

/// Query paths of current and saved rows across accounts only after local
/// candidates fail. The digest, when known, always wins over name and size.
pub fn inspect_media_row(
    root: &Path,
    row: &MediaRow,
    twins: impl FnOnce(&str) -> Vec<PathBuf>,
) -> Inspection {
    if row.is_placeholder() {
        return Inspection::Placeholder;
    }
    let Some(path) = row_path(root, row) else {
        return Inspection::Missing {
            path: None,
            broken_link: false,
        };
    };
    if path.is_file() {
        return Inspection::Present(path);
    }
    let shared = root.join(SHARED);
    let (target, broken_link) = match entry(&path) {
        Ok(None) => (path.clone(), false),
        Ok(Some(_)) => match broken_shared_link_target(&path, &shared) {
            Some(target) => (target, true),
            None => return Inspection::Kept,
        },
        Err(_) => return Inspection::Kept,
    };
    let path_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let name = row
        .file_name
        .as_deref()
        .and_then(basename)
        .unwrap_or(path_name);
    let mut alternates = Vec::new();
    if let Some(dir) = path.parent()
        && let Some(folder) = dir.file_name().and_then(|n| n.to_str())
    {
        for alt in chat_folder_alternates(folder) {
            let alternate = dir.with_file_name(alt);
            alternates.push(alternate.join(path_name));
            if name != path_name {
                alternates.push(alternate.join(name));
            }
        }
    }
    let mut seen = HashSet::new();
    let mut check = |candidate: &PathBuf| {
        candidate != &target && seen.insert(candidate.clone()) && matches_copy(row, name, candidate)
    };
    let source = if let Some(hash) = row.hash() {
        // A short, conflicting chat file and an occupied bucket can each
        // add a suffix. The stored path carries the first one, even when
        // Telegram's original file_name does not. Verify every candidate.
        std::iter::once(name)
            .chain((name != path_name).then_some(path_name))
            .flat_map(|base| {
                shared_candidates(&shared, base, Some(hash))
                    .chain(shared_candidates(&shared, base, None))
            })
            .find(&mut check)
    } else {
        // Name and size alone only qualify the legacy first shared entry.
        resolve_shared_file_path(&shared, name, None).filter(&mut check)
    }
    .or_else(|| alternates.into_iter().find(&mut check))
    .or_else(|| {
        let mut distinct = HashSet::new();
        twins(row.hash()?)
            .into_iter()
            .filter(|p| distinct.insert(p.clone()))
            .take(TWIN_LIMIT)
            .filter_map(|p| resolve_stored_media_path(root, &p))
            .find(&mut check)
    });
    match source {
        Some(source) => Inspection::Restorable(Restore {
            path,
            target,
            source,
            broken_link,
        }),
        None => Inspection::Missing {
            path: Some(path),
            broken_link,
        },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoreOutcome {
    Restored,
    ConcurrentWinner,
}

// A rename, hard link or copied file can already be visible when the last
// directory sync failed. Retry that publication barrier before accepting it.
// A repaired shared target may live in a different physical directory.
fn confirm_existing(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.is_symlink() {
        sync_parents(path)
    } else {
        sync_dir(parent(path)?)
    }
}

/// The row's folder lies in the media folder: as it resolves, or as it is
/// named there with no `..`. A chat folder in the media folder may be a link
/// to another disk; 9.x restores through it (media_integrity.py:391-413).
fn chat_folder_inside(root: &Path, folder: &Path) -> io::Result<()> {
    if require_inside(root, folder).is_ok() {
        return Ok(());
    }
    let named = std::path::absolute(folder)?;
    if named.starts_with(std::path::absolute(root)?)
        && !named
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Ok(());
    }
    Err(io::ErrorKind::PermissionDenied.into())
}

pub fn restore_from_copy(root: &Path, copy: &Restore) -> io::Result<RestoreOutcome> {
    restore(root, copy).inspect_err(|e| {
        // The kind only: the path names the chat's folder.
        ta_say::say!(
            Warn,
            "media_integrity",
            "Could not restore a media file from its copy: I/O error ({:?})",
            e.kind()
        );
    })
}

fn restore(root: &Path, copy: &Restore) -> io::Result<RestoreOutcome> {
    let shared = root.join(SHARED);
    chat_folder_inside(root, parent(&copy.path)?)?;
    if copy.broken_link {
        require_inside(&shared, parent(&copy.target)?)?;
        if crate::layout::shared_link_target(&copy.path, &shared).as_ref() != Some(&copy.target) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    } else if copy.target != copy.path {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let real = copy.source.canonicalize()?;
    if !real.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let result = if !copy.broken_link && shared.canonicalize().is_ok_and(|s| real.starts_with(s)) {
        link_relative(&copy.source, &copy.target, true)
    } else {
        place_copy(&copy.source, &copy.target)
    };
    match result {
        Ok(()) if copy.path.is_file() => Ok(RestoreOutcome::Restored),
        Ok(()) => Err(io::ErrorKind::NotFound.into()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && copy.path.is_file() => {
            confirm_existing(&copy.path)?;
            Ok(RestoreOutcome::ConcurrentWinner)
        }
        Err(e) => Err(e),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepairOutcome {
    NotVisible,
    /// Includes a concurrent publisher that won the destination.
    Present,
    Placeholder,
    /// Entry left alone, including a truncated file whose refetch write failed.
    Kept,
    Restored,
    Refetch,
    Missing,
}

pub fn repair_media_row(
    root: &Path,
    row: &MediaRow,
    refetch: bool,
    twins: impl FnOnce(&str) -> Vec<PathBuf>,
    apply: impl FnOnce(&MediaKey, StorageAction) -> WriteOutcome,
) -> RepairOutcome {
    let Some(visible) = visible_media_root(root) else {
        return RepairOutcome::NotVisible;
    };
    let (path, outcome) = match inspect_media_row(root, row, twins) {
        Inspection::Present(path) => {
            if confirm_existing(&path).is_err() {
                return RepairOutcome::Kept;
            }
            (Some(path), RepairOutcome::Present)
        }
        Inspection::Placeholder => return RepairOutcome::Placeholder,
        Inspection::Kept => return RepairOutcome::Kept,
        Inspection::Restorable(copy) => match restore_from_copy(root, &copy) {
            Ok(RestoreOutcome::Restored) => (Some(copy.path), RepairOutcome::Restored),
            Ok(RestoreOutcome::ConcurrentWinner) => (Some(copy.path), RepairOutcome::Present),
            Err(_) => (Some(copy.path), RepairOutcome::Missing),
        },
        Inspection::Missing { path, .. } => (path, RepairOutcome::Missing),
    };
    if refetch && let Some(path) = path {
        let needs_refetch = if outcome == RepairOutcome::Missing {
            missing_under_root(&path, &visible)
        } else {
            cut_short_state(&path) == Some(CutShort::Truncated)
        };
        if needs_refetch {
            return match apply(&row.key, StorageAction::RefetchKeepingPath) {
                WriteOutcome::Changed => RepairOutcome::Refetch,
                WriteOutcome::Failed if outcome != RepairOutcome::Missing => RepairOutcome::Kept,
                WriteOutcome::Failed | WriteOutcome::Unchanged => outcome,
            };
        }
    }
    outcome
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct CheckOptions {
    pub repair: bool,
    pub chat_id: Option<i64>,
}

#[derive(Default, Debug, Eq, PartialEq)]
pub struct Report {
    pub checked: usize,
    pub present: usize,
    pub broken_links: usize,
    pub missing_files: usize,
    pub restorable: usize,
    pub refetch: usize,
    pub refetch_failed: usize,
    pub restored: usize,
    pub restore_failed: usize,
    pub kept: usize,
    pub placeholders: usize,
    pub not_provable: usize,
    pub recoverable: usize,
    pub recovered: usize,
    pub recover_failed: usize,
    pub media_root_not_visible: usize,
    pub truncated: usize,
    pub suspicious: usize,
    pub dimensions_missing: usize,
    pub dimensions_unreadable: usize,
    pub dimensions_filled: usize,
    pub dimensions_fill_failed: usize,
}

impl Report {
    pub fn exit_code(&self, repair: bool) -> u8 {
        let failed = if repair {
            self.restore_failed
                + self.refetch_failed
                + self.recover_failed
                + self.dimensions_fill_failed
        } else {
            self.broken_links + self.missing_files + self.recoverable + self.truncated
        };
        u8::from(self.media_root_not_visible > 0 || failed > 0)
    }

    fn missing(&mut self, broken: bool) {
        if broken {
            self.broken_links += 1;
        } else {
            self.missing_files += 1;
        }
    }

    fn mark_refetch(&mut self, result: WriteOutcome) {
        match result {
            WriteOutcome::Changed => self.refetch += 1,
            WriteOutcome::Failed => self.refetch_failed += 1,
            WriteOutcome::Unchanged => (),
        }
    }
}

// The winner of a restore race can still be present on the next scan.
// Verify and probe one open file so a path replacement cannot mix the two.
fn photo_dimensions(path: &Path, expected: Option<&str>) -> Option<(u32, u32)> {
    let mut file = fs::File::open(path).ok()?;
    if let Some(expected) = expected {
        if hash_file(&mut file).ok()? != expected {
            return None;
        }
        file.rewind().ok()?;
    }
    image_header_size_from_file(file)
}

/// Stream current rows in account order (recommended batch size BATCH_SIZE).
/// No rows are consumed on an invisible mount. Read failures propagate to the
/// caller. Individual write failures are counted and do not halt the scan.
pub fn check_media<E>(
    root: &Path,
    rows: impl IntoIterator<Item = Result<MediaRow, E>>,
    options: CheckOptions,
    mut twins: impl FnMut(&str) -> Vec<PathBuf>,
    mut apply: impl FnMut(&MediaKey, StorageAction) -> WriteOutcome,
) -> Result<Report, E> {
    let mut report = Report::default();
    let Some(visible) = visible_media_root(root) else {
        report.media_root_not_visible = 1;
        return Ok(report);
    };
    for row in rows {
        let row = row?;
        if options.chat_id.is_some_and(|id| id != row.chat_id) {
            continue;
        }
        let mut write = |action| apply(&row.key, action);
        if !row.downloaded {
            if file_in_place(root, &row) {
                report.recoverable += 1;
                if options.repair {
                    if !row_path(root, &row).is_some_and(|path| confirm_existing(&path).is_ok()) {
                        report.recover_failed += 1;
                        continue;
                    }
                    match write(StorageAction::MarkDownloaded) {
                        WriteOutcome::Changed => report.recovered += 1,
                        WriteOutcome::Failed => report.recover_failed += 1,
                        WriteOutcome::Unchanged => (),
                    }
                }
            }
            continue;
        }
        report.checked += 1;
        let (path, restored) = match inspect_media_row(root, &row, &mut twins) {
            Inspection::Placeholder => {
                report.placeholders += 1;
                continue;
            }
            Inspection::Kept => {
                report.kept += 1;
                continue;
            }
            Inspection::Present(path) => {
                if options.repair && confirm_existing(&path).is_err() {
                    report.restore_failed += 1;
                    continue;
                }
                (path, false)
            }
            Inspection::Restorable(copy) => {
                report.missing(copy.broken_link);
                report.restorable += 1;
                if !options.repair {
                    continue;
                }
                match restore_from_copy(root, &copy) {
                    Ok(RestoreOutcome::Restored) => {
                        report.restored += 1;
                        (copy.path, true)
                    }
                    Ok(RestoreOutcome::ConcurrentWinner) => (copy.path, false),
                    Err(_) => {
                        report.restore_failed += 1;
                        continue;
                    }
                }
            }
            Inspection::Missing { path, broken_link } => {
                report.missing(broken_link);
                if !path.is_some_and(|p| missing_under_root(&p, &visible)) {
                    report.not_provable += 1;
                } else if options.repair {
                    report.mark_refetch(write(StorageAction::RefetchKeepingPath));
                } else {
                    report.refetch += 1;
                }
                continue;
            }
        };
        match cut_short_state(&path) {
            Some(CutShort::Truncated) => {
                report.truncated += 1;
                if options.repair {
                    report.mark_refetch(write(StorageAction::RefetchKeepingPath));
                }
            }
            Some(CutShort::Suspicious) => report.suspicious += 1,
            None if !restored => report.present += 1,
            None => (),
        }
        if row.kind == "photo" && row.width.is_none() && row.height.is_none() {
            let Some((width, height)) = photo_dimensions(&path, row.hash()) else {
                report.dimensions_unreadable += 1;
                continue;
            };
            report.dimensions_missing += 1;
            if options.repair {
                match write(StorageAction::FillDimensions { width, height }) {
                    WriteOutcome::Changed => report.dimensions_filled += 1,
                    WriteOutcome::Failed => report.dimensions_fill_failed += 1,
                    WriteOutcome::Unchanged => (),
                }
            }
        }
    }
    Ok(report)
}

/// Count-only terminal output for check-media. No row identifiers or paths.
pub fn format_media_check(r: &Report, repair: bool) -> Vec<String> {
    if r.media_root_not_visible != 0 {
        return vec![
            "Media check: the media folder is not visible here (missing, unreadable or empty).".into(),
            "  Nothing was checked or changed. Mount the media volume, or set MEDIA_PATH, and run it again.".into(),
        ];
    }
    let head = if repair {
        "Media check and repair:"
    } else {
        "Media check (dry run, nothing changed; run with --repair to fix):"
    };
    let mut lines = vec![head.into()];
    let mut line = |label: &str, count: usize, suffix: &str| {
        lines.push(format!("  {label:<27}{count}{suffix}"));
    };
    line("Rows checked:", r.checked, "");
    line("Files in place:", r.present, "");
    line(
        "Broken links:",
        r.broken_links,
        "  (a link into _shared whose file is gone)",
    );
    line(
        "Missing files:",
        r.missing_files,
        "  (nothing at the row's path)",
    );
    if repair {
        line("Restored from a copy:", r.restored, "");
        line(
            "Marked to download again:",
            r.refetch,
            "  (the next backup fetches them from Telegram)",
        );
        if r.restore_failed > 0 {
            line("Could not restore:", r.restore_failed, "  (see the log)");
        }
        if r.refetch_failed > 0 {
            line("Could not mark:", r.refetch_failed, "  (see the log)");
        }
    } else {
        line(
            "Copy found on disk:",
            r.restorable,
            "  (--repair puts it back)",
        );
        line(
            "No copy on disk:",
            r.refetch,
            "  (--repair marks them to download again)",
        );
    }
    if r.truncated > 0 {
        line(
            "Cut short:",
            r.truncated,
            "  (a video or audio file whose download stopped early; --repair marks them to download again)",
        );
    }
    if r.suspicious > 0 {
        line(
            "Possibly damaged:",
            r.suspicious,
            "  (no index, but the size does not match a download that stopped early; not marked)",
        );
    }
    if r.not_provable > 0 {
        line(
            "Not marked:",
            r.not_provable,
            "  (the row's folder is not under the media folder here, so the file is not provably gone)",
        );
    }
    if r.recoverable > 0 {
        if repair {
            line(
                "Marked downloaded again:",
                r.recovered,
                "  (marked not downloaded earlier, and the file is at its path)",
            );
            if r.recover_failed > 0 {
                line(
                    "Could not mark downloaded:",
                    r.recover_failed,
                    "  (see the log)",
                );
            }
        } else {
            line(
                "File back at its path:",
                r.recoverable,
                "  (marked not downloaded earlier; --repair marks it downloaded again)",
            );
        }
    }
    if r.dimensions_missing > 0 {
        if repair {
            line(
                "Photo sizes filled:",
                r.dimensions_filled,
                "  (read from the file header)",
            );
            if r.dimensions_fill_failed > 0 {
                line(
                    "Could not store a size:",
                    r.dimensions_fill_failed,
                    "  (see the log)",
                );
            }
        } else {
            line(
                "Photos without size:",
                r.dimensions_missing,
                "  (--repair reads it from the file header)",
            );
        }
    }
    if r.dimensions_unreadable > 0 {
        line(
            "Size not readable:",
            r.dimensions_unreadable,
            "  (left as it is)",
        );
    }
    if r.kept > 0 {
        line(
            "Left alone:",
            r.kept,
            "  (an entry this process cannot read)",
        );
    }
    if r.placeholders > 0 {
        line(
            "Placeholders:",
            r.placeholders,
            "  (locations, contacts and polls have no file; an old .bin path on them is left as it is)",
        );
    }
    lines
}
