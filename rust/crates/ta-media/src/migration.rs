//! One-time flat-to-sharded migration. Run before starting archive writers.
use crate::{
    atomic::{compute_file_hash, ensure_dir, marker, place_copy, swap_link, symlink, sync_dir},
    layout::{SHARED, entry, parent, relative_to, require_inside},
};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

pub const SHARD_MARKER: &str = ".sharded";

#[derive(Default, Debug, Eq, PartialEq)]
pub struct MigrationReport {
    pub migrated: usize,
    pub adopted: usize,
    pub deferred: usize,
    pub already_complete: bool,
    pub marker_written: bool,
}

struct Link {
    path: PathBuf,
    original: PathBuf,
}

type Links = HashMap<OsString, Vec<Link>>;

// tempfile's .tmpXXXXXX.relink and Python's <name>.<uuid hex>.relink.
fn temporary_link(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".relink") else {
        return false;
    };
    stem.strip_prefix(".tmp")
        .is_some_and(|id| id.len() == 6 && id.bytes().all(|c| c.is_ascii_alphanumeric()))
        || stem.rsplit_once('.').is_some_and(|(base, id)| {
            !base.is_empty() && id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
        })
}

// Index once by target basename, including aliases produced by content dedup.
// If a folder cannot be inspected, no flat file is safe to remove.
fn index_links(root: &Path, shared: &Path) -> io::Result<Links> {
    let mut links = Links::new();
    let mut dirs = vec![shared.to_owned()];
    for dir in fs::read_dir(root)? {
        let dir = dir?;
        if !dir.file_type()?.is_dir() || dir.file_name().as_encoded_bytes().starts_with(b"_") {
            continue;
        }
        dirs.push(dir.path());
    }
    // An interrupted run can also have left a shard referring to a flat entry.
    for dir in fs::read_dir(shared)? {
        let dir = dir?;
        if dir.file_name().len() == 2 && dir.file_type()?.is_dir() {
            dirs.push(dir.path());
        }
    }
    for dir in dirs {
        let mut has_shard_links = false;
        for file in fs::read_dir(&dir)? {
            let file = file?;
            if !file.file_type()?.is_symlink() {
                continue;
            }
            let original = fs::read_link(file.path())?;
            let target = dir.join(&original);
            let Some(name) = target.file_name() else {
                continue;
            };
            let Some(folder) = target.parent() else {
                continue;
            };
            match folder.canonicalize() {
                Ok(real) if real == shared => {
                    // A live chat alias may have the same suffix as a staging link.
                    // Only clean dangling links to absent flat entries we manage.
                    if !dir.starts_with(shared)
                        && file.file_name().to_str().is_some_and(temporary_link)
                        && entry(&target)?.is_none()
                    {
                        fs::remove_file(file.path())?;
                        continue;
                    }
                    links.entry(name.to_owned()).or_default().push(Link {
                        path: file.path(),
                        original,
                    });
                }
                Ok(real) if real.parent() == Some(shared) => has_shard_links = true,
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        // A previous run may have stopped after a swap but before its sync.
        // Such links no longer appear in the flat source's reference list.
        if has_shard_links {
            sync_dir(&dir)?;
        }
    }
    Ok(links)
}

fn relink(links: &[Link], dest: &Path, created: bool) -> io::Result<()> {
    let mut changed = Vec::new();
    for link in links {
        let result = parent(&link.path)
            .and_then(|dir| relative_to(dest, dir))
            .and_then(|new| {
                swap_link(&link.path, &link.original, &new)?;
                changed.push((link, new));
                sync_dir(parent(&link.path)?)
            });
        if let Err(error) = result {
            let mut rolled_back = true;
            for (prior, new) in changed.into_iter().rev() {
                if swap_link(&prior.path, &new, &prior.original)
                    .and_then(|()| sync_dir(parent(&prior.path)?))
                    .is_err()
                {
                    rolled_back = false;
                }
            }
            // A failed rollback can leave a live reference to the new entry.
            if created && rolled_back {
                let _ = fs::remove_file(dest);
            }
            return Err(error);
        }
    }
    Ok(())
}

fn migrate_one(shared: &Path, src: &Path, links: &[Link]) -> io::Result<bool> {
    let hash = compute_file_hash(src)?;
    let bucket = shared.join(&hash[..2]);
    require_inside(shared, &bucket)?;
    ensure_dir(&bucket)?;
    let dest = bucket.join(src.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let created = entry(&dest)?.is_none();
    if !created {
        if compute_file_hash(&dest)? != hash || dest.canonicalize()? == src {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
    } else if src.symlink_metadata()?.is_symlink() {
        let target = fs::read_link(src)?;
        let rewritten = if target.is_absolute() {
            target
        } else {
            // Moving one level down needs exactly one additional parent.
            Path::new("..").join(target)
        };
        symlink(rewritten, &dest)?;
    } else {
        place_copy(src, &dest)?;
    }
    // Include adopted entries and newly created symlinks. A hard link alone
    // does not flush the original file's contents.
    #[cfg(unix)]
    if dest.symlink_metadata()?.is_file() {
        fs::File::open(&dest)?.sync_all()?;
    }
    sync_dir(&bucket)?;
    relink(links, &dest, created)?;
    fs::remove_file(src)?;
    Ok(created)
}

fn run(root: &Path, report: &mut MigrationReport) -> io::Result<()> {
    let shared = root.join(SHARED);
    if entry(&shared)?.is_none() {
        return Ok(());
    }
    let shared = shared.canonicalize()?;
    let seal = shared.join(SHARD_MARKER);
    if seal.try_exists()? {
        report.already_complete = true;
        return Ok(());
    }
    let mut flat = HashSet::new();
    for item in fs::read_dir(&shared)? {
        let item = item?;
        let kind = item.file_type()?;
        let name = item.file_name();
        if (kind.is_file() || kind.is_symlink())
            && !name.as_encoded_bytes().starts_with(b".")
            && !name.as_encoded_bytes().ends_with(b".part")
        {
            flat.insert(item.path());
        }
    }
    if !flat.is_empty() {
        let links = index_links(root, &shared)?;
        // An alias becomes ready only after relink has switched it to its
        // target's permanent name. Failed dependencies and cycles stay flat.
        let mut ready = flat.clone();
        for (name, references) in &links {
            if flat.contains(&shared.join(name)) {
                for link in references {
                    ready.remove(&link.path);
                }
            }
        }
        let mut ready: Vec<_> = ready.into_iter().collect();
        while let Some(path) = ready.pop() {
            let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            let refs = links.get(name).map_or(&[][..], Vec::as_slice);
            match migrate_one(&shared, &path, refs) {
                Ok(true) => report.migrated += 1,
                Ok(false) => report.adopted += 1,
                Err(_) => continue,
            }
            flat.remove(&path);
            ready.extend(
                refs.iter()
                    .filter(|link| flat.contains(&link.path))
                    .map(|link| link.path.clone()),
            );
        }
        report.deferred += flat.len();
    }
    if report.deferred == 0 {
        marker(&seal, b"sharding migration complete\n")?;
        report.marker_written = true;
    }
    Ok(())
}

pub fn migrate_shared_media(root: &Path) -> MigrationReport {
    let mut report = MigrationReport::default();
    if run(root, &mut report).is_err() {
        report.deferred += 1;
    }
    report
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_link_changed_after_indexing_rolls_back_earlier_swaps() {
        let root = tempfile::tempdir().unwrap();
        let flat = root.path().join("flat");
        let dest = root.path().join("shard");
        fs::write(&flat, b"original").unwrap();
        fs::hard_link(&flat, &dest).unwrap();
        let links = ["first", "second"].map(|name| Link {
            path: root.path().join(name),
            original: "flat".into(),
        });
        symlink("flat", &links[0].path).unwrap();
        symlink("changed", &links[1].path).unwrap();
        assert!(relink(&links, &dest, true).is_err());
        assert_eq!(fs::read_link(&links[0].path).unwrap(), Path::new("flat"));
        assert_eq!(fs::read_link(&links[1].path).unwrap(), Path::new("changed"));
        assert_eq!(fs::read(&links[0].path).unwrap(), b"original");
        assert!(!dest.exists());
        assert_eq!(root.path().read_dir().unwrap().count(), 3);
    }
}
