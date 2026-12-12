//! One-time flat-to-sharded migration. Run before starting archive writers.
use crate::{
    atomic::{
        compute_file_hash, ensure_dir, marker, place_copy, swap_link, symlink, sync_dir,
        sync_parents,
    },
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

// Index once by target basename, including aliases produced by content dedup.
// If a folder cannot be inspected, no flat file is safe to remove.
fn index_links(root: &Path, shared: &Path, mut dirs: HashSet<PathBuf>) -> io::Result<Links> {
    let mut links = Links::new();
    let root = root.canonicalize()?;
    dirs.insert(shared.to_owned());
    for dir in fs::read_dir(&root)? {
        let dir = dir?;
        if dir.file_name().as_encoded_bytes().starts_with(b"_") {
            continue;
        }
        let kind = dir.file_type()?;
        if kind.is_dir() {
            dirs.insert(dir.path());
        } else if kind.is_symlink() {
            // Downloads allow chat folders redirected anywhere inside the
            // archive. Inspect each physical directory exactly once.
            let path = dir.path();
            let real = path.canonicalize()?;
            let metadata = real.metadata()?;
            if metadata.is_file() {
                continue;
            }
            if !metadata.is_dir() || !real.starts_with(&root) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            sync_parents(&path)?;
            dirs.insert(real);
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
                    // A dangling alias can have a staging suffix. Only the
                    // creator of a temporary link knows it is safe to remove.
                    links.entry(name.to_owned()).or_default().push(Link {
                        path: file.path(),
                        original,
                    });
                }
                Ok(real) if real.starts_with(shared) => has_shard_links = true,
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

// Comparing only the final canonical path misses a dependency on a flat
// symlink. Relinking an intermediate alias would turn the shard into a loop.
fn depends_on_source(dest: &Path, src: &Path) -> io::Result<bool> {
    let mut path = dest.to_owned();
    let mut seen = HashSet::new();
    while path.symlink_metadata()?.is_symlink() {
        if !seen.insert(path.clone()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let target = parent(&path)?.join(fs::read_link(&path)?);
        path = parent(&target)?
            .canonicalize()?
            .join(target.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        if path == src {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_one(shared: &Path, src: &Path, links: &[Link]) -> io::Result<bool> {
    let hash = compute_file_hash(src)?;
    let bucket = shared.join(&hash[..2]);
    require_inside(shared, &bucket)?;
    ensure_dir(&bucket)?;
    let bucket = bucket.canonicalize()?;
    if bucket == shared || !bucket.starts_with(shared) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let dest = bucket.join(src.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let created = entry(&dest)?.is_none();
    if !created {
        if dest.canonicalize()? == src
            || depends_on_source(&dest, src)?
            || compute_file_hash(&dest)? != hash
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
    } else if src.symlink_metadata()?.is_symlink() {
        let original = src.canonicalize()?;
        let target = fs::read_link(src)?;
        let rewritten = if target.is_absolute() {
            target
        } else {
            // The bucket can redirect several levels down. Preserve the
            // referenced entry, including a final symlink, from its real base.
            relative_to(&shared.join(target), &bucket)?
        };
        symlink(rewritten, &dest)?;
        if !dest.canonicalize().is_ok_and(|real| real == original)
            || !compute_file_hash(&dest).is_ok_and(|digest| digest == hash)
        {
            fs::remove_file(&dest)?;
            return Err(io::ErrorKind::InvalidData.into());
        }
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

// Lock a stable entry before inspecting the marker or taking a snapshot.
// Otherwise another run could adopt a new shard before its creator rolls back.
fn migration_lock(shared: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    let lock = fs::File::open(shared)?;
    #[cfg(not(unix))]
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(shared.join(".ta-migrate.lock"))?;
    lock.try_lock().map_err(io::Error::other)?;
    Ok(lock)
}

fn run(root: &Path, report: &mut MigrationReport) -> io::Result<()> {
    let shared = root.join(SHARED);
    if entry(&shared)?.is_none() {
        return Ok(());
    }
    let shared = shared.canonicalize()?;
    let _lock = migration_lock(&shared)?;
    let seal = shared.join(SHARD_MARKER);
    if seal.try_exists()? {
        report.already_complete = true;
        return Ok(());
    }
    let mut flat = HashSet::new();
    let mut buckets = HashSet::new();
    for item in fs::read_dir(&shared)? {
        let item = item?;
        let kind = item.file_type()?;
        let name = item.file_name();
        // A contained bucket redirect is a directory to index, not a
        // flat blob. A previous run can have left aliases in that bucket.
        if name.len() == 2 && kind.is_dir() {
            buckets.insert(item.path());
        } else if name.len() == 2
            && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
            && kind.is_symlink()
            && item.path().is_dir()
        {
            let real = item.path().canonicalize()?;
            if real == shared || !real.starts_with(&shared) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            sync_parents(&item.path())?;
            buckets.insert(real);
        } else if (kind.is_file() || kind.is_symlink())
            && !name.as_encoded_bytes().starts_with(b".")
            && !name.as_encoded_bytes().ends_with(b".part")
        {
            flat.insert(item.path());
        }
    }
    if !flat.is_empty() {
        let links = index_links(root, &shared, buckets)?;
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
    fn overlapping_migration_cannot_adopt_a_shard_during_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let shared = root.join(SHARED);
        fs::create_dir(&shared).unwrap();
        fs::create_dir(root.join("7")).unwrap();
        let flat = shared.join("file");
        fs::write(&flat, b"data").unwrap();
        let alias = root.join("7/doc");
        symlink("../_shared/file", &alias).unwrap();

        let lock = migration_lock(&shared).unwrap();
        let bucket = shared.join(&compute_file_hash(&flat).unwrap()[..2]);
        fs::create_dir(&bucket).unwrap();
        fs::hard_link(&flat, bucket.join("file")).unwrap();
        let other = migrate_shared_media(root);
        assert_eq!(
            (other.deferred, other.adopted, other.marker_written),
            (1, 0, false)
        );
        assert!(flat.exists());
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new("../_shared/file"));
        drop(lock);

        let retry = migrate_shared_media(root);
        assert_eq!((retry.adopted, retry.marker_written), (1, true));
        assert!(!flat.exists());
        assert_eq!(fs::read(alias).unwrap(), b"data");
    }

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
