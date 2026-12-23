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

fn link_dirs(
    root: &Path,
    shared: &Path,
    mut dirs: HashSet<PathBuf>,
) -> io::Result<HashSet<PathBuf>> {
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
    Ok(dirs)
}

// Follow only named entries beyond the directories scanned in full. Multiple
// aliases can converge on the same link, which must be swapped exactly once.
fn index_links(
    shared: &Path,
    dirs: &HashSet<PathBuf>,
    flat: &HashSet<PathBuf>,
) -> io::Result<(Links, HashSet<PathBuf>)> {
    let mut links = Links::new();
    let mut followed = HashSet::new();
    let mut to_sync = HashSet::new();
    for dir in dirs {
        for file in fs::read_dir(dir)? {
            let file = file?;
            if !file.file_type()?.is_symlink() {
                continue;
            }
            let mut path = file.path();
            loop {
                let original = fs::read_link(&path)?;
                let base = parent(&path)?;
                let target = base.join(&original);
                let Some(name) = target.file_name() else {
                    break;
                };
                // Resolve directory redirects and ".." physically, but keep
                // the final component even when it is itself a flat alias.
                let folder = match parent(&target)?.canonicalize() {
                    Ok(real) => real,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    Err(e) => return Err(e),
                };
                let next = folder.join(name);
                let managed = base.starts_with(shared) || dirs.contains(base);
                if folder == shared {
                    if !flat.contains(&next) {
                        break;
                    }
                    // Never swap an unmanaged alias that points back into the archive.
                    if !managed {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    links
                        .entry(name.to_owned())
                        .or_default()
                        .push(Link { path, original });
                    break;
                }
                // A previous run may have swapped this hop but stopped before
                // syncing its directory. It no longer names the flat source.
                if managed && folder.starts_with(shared) {
                    to_sync.insert(base.to_owned());
                }
                if dirs.contains(&folder)
                    || !entry(&next)?.is_some_and(|m| m.is_symlink())
                    || !followed.insert(next.clone())
                {
                    break;
                }
                path = next;
            }
        }
    }
    Ok((links, to_sync))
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

/// Closing the file does not release the lock while a child process still has
/// a copy of it between fork and exec. Unlock on every way out.
struct Lock(fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// Lock a stable entry before inspecting the marker or taking a snapshot.
// Otherwise another run could adopt a new shard before its creator rolls back.
fn migration_lock(shared: &Path) -> io::Result<Lock> {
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
    Ok(Lock(lock))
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
        let dirs = link_dirs(root, &shared, buckets)?;
        let (links, to_sync) = index_links(&shared, &dirs, &flat)?;
        for dir in to_sync {
            sync_dir(&dir)?;
        }
        // An alias becomes ready only after relink has switched it to its
        // target's permanent name. Failed dependencies and cycles stay flat.
        let mut ready = flat.clone();
        for link in links.values().flatten() {
            ready.remove(&link.path);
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
        marker(&seal, b"sharding migration complete\n").inspect_err(|e| {
            ta_say::say!(
                Error,
                "migrate_shared_media",
                "Failed to write migration marker: I/O error ({:?})",
                e.kind()
            );
        })?;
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

    fn redirected_bucket(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let shared = root.join(SHARED);
        let bucket = shared.join("nested/bucket");
        fs::create_dir_all(&bucket).unwrap();
        let flat = shared.join("x");
        fs::write(&flat, b"data").unwrap();
        let hash = compute_file_hash(&flat).unwrap();
        symlink("nested/bucket", shared.join(&hash[..2])).unwrap();
        fs::create_dir(root.join("7")).unwrap();
        let chat = root.join("7/doc");
        symlink(format!("../_shared/{}/other", &hash[..2]), &chat).unwrap();
        (shared, bucket, chat)
    }

    // The second handle is what a child holds between fork and exec.
    #[test]
    fn a_finished_migration_leaves_no_lock_to_a_child_process() {
        let dir = tempfile::tempdir().unwrap();
        let lock = migration_lock(dir.path()).unwrap();
        let _child = lock.0.try_clone().unwrap();
        assert!(migration_lock(dir.path()).is_err());
        drop(lock);
        assert!(migration_lock(dir.path()).is_ok());
    }

    #[test]
    fn converging_bucket_aliases_relink_only_the_physical_hop_naming_each_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (shared, bucket, chat) = redirected_bucket(root);
        let nested = shared.join("nested");
        let hop = nested.join("intermediate");
        symlink("../x", &hop).unwrap();
        symlink("../intermediate", bucket.join("other")).unwrap();
        symlink(&hop, bucket.join("second")).unwrap();

        // ".." after a redirected directory must use its physical parent.
        fs::create_dir_all(nested.join("deep/child")).unwrap();
        symlink("deep/child", nested.join("via")).unwrap();
        symlink("x", shared.join("alias")).unwrap();
        symlink("through", nested.join("deep/intermediate")).unwrap();
        symlink("../../alias", nested.join("deep/through")).unwrap();
        let third = bucket.join("third");
        symlink("../via/../intermediate", &third).unwrap();
        assert_eq!(fs::read(&chat).unwrap(), b"data");
        assert_eq!(fs::read(&third).unwrap(), b"data");

        let report = migrate_shared_media(root);
        assert_eq!(
            (report.migrated, report.deferred, report.marker_written),
            (2, 0, true)
        );
        assert!(!shared.join("x").exists());
        assert!(!shared.join("alias").is_symlink());
        assert_eq!(fs::read_link(&hop).unwrap(), Path::new("bucket/x"));
        assert_eq!(
            fs::read_link(bucket.join("other")).unwrap(),
            Path::new("../intermediate")
        );
        assert_eq!(fs::read_link(bucket.join("second")).unwrap(), hop);
        assert_eq!(
            fs::read_link(&third).unwrap(),
            Path::new("../via/../intermediate")
        );
        assert_eq!(
            fs::read_link(nested.join("deep/through")).unwrap(),
            Path::new("../bucket/alias")
        );
        for path in [chat, bucket.join("second"), third] {
            assert_eq!(fs::read(path).unwrap(), b"data");
        }
    }

    #[test]
    fn retry_syncs_a_previously_swapped_indirect_link_before_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (shared, bucket, chat) = redirected_bucket(&root);
        let flat = shared.join("x");
        let dest = bucket.join("x");
        let hops = shared.join("nested/hops");
        fs::create_dir(&hops).unwrap();
        symlink("../first", bucket.join("other")).unwrap();
        symlink("hops/second", shared.join("nested/first")).unwrap();
        symlink("../../x", hops.join("second")).unwrap();
        fs::write(&dest, b"conflict").unwrap();
        let report = migrate_shared_media(&root);
        assert_eq!((report.deferred, report.marker_written), (1, false));
        assert_eq!(fs::read(&chat).unwrap(), b"data");

        // Resume between the last rename and its directory sync.
        fs::write(&dest, b"data").unwrap();
        fs::remove_file(hops.join("second")).unwrap();
        symlink("../bucket/x", hops.join("second")).unwrap();
        let dirs = link_dirs(&root, &shared, HashSet::from([bucket])).unwrap();
        let (_, to_sync) = index_links(&shared, &dirs, &HashSet::from([flat.clone()])).unwrap();
        assert!(to_sync.contains(&shared.join("nested")));
        assert!(to_sync.contains(&hops));
        let retry = migrate_shared_media(&root);
        assert_eq!((retry.adopted, retry.marker_written), (1, true));
        assert!(!flat.exists());
        assert_eq!(fs::read(chat).unwrap(), b"data");
    }

    #[test]
    fn dangling_and_cyclic_hops_are_left_intact_without_scanning_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (shared, bucket, chat) = redirected_bucket(root);
        let nested = shared.join("nested");
        symlink("../lost", bucket.join("other")).unwrap();
        symlink("missing/file", nested.join("lost")).unwrap();
        symlink("../absent", bucket.join("dangling")).unwrap();
        symlink("../loop", bucket.join("cycle")).unwrap();
        symlink("loop", nested.join("loop")).unwrap();
        // A directory loop in an unrelated sibling must never be resolved.
        symlink("loop/file", nested.join("unrelated")).unwrap();
        assert!(migrate_shared_media(root).marker_written);
        assert_eq!(
            fs::read_link(nested.join("loop")).unwrap(),
            Path::new("loop")
        );
        assert_eq!(
            fs::read_link(bucket.join("dangling")).unwrap(),
            Path::new("../absent")
        );
        fs::create_dir(nested.join("missing")).unwrap();
        fs::write(nested.join("missing/file"), b"restored").unwrap();
        assert_eq!(fs::read(chat).unwrap(), b"restored");
    }

    #[test]
    fn unmanaged_hop_back_to_a_flat_source_defers_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (shared, bucket, chat) = redirected_bucket(root);
        let hop = outside.path().join("hop");
        let flat = shared.join("x");
        symlink(&flat, &hop).unwrap();
        symlink(&hop, bucket.join("other")).unwrap();
        let report = migrate_shared_media(root);
        assert_eq!((report.deferred, report.marker_written), (1, false));
        assert_eq!(fs::read_link(hop).unwrap(), flat);
        assert_eq!(fs::read(chat).unwrap(), b"data");
        assert!(!bucket.join("x").exists());
    }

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
