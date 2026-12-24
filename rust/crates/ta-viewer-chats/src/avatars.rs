use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

// The URL only advertises availability. The media route resolves the actual
// file again when serving it. Key the directory index on its modification time.
// Each key carries the avatar route's rule for that account (ta_db::AvatarPhotos),
// so the list advertises exactly the files the route would serve.
#[derive(Clone, Default)]
pub(crate) struct Avatars(Arc<Mutex<HashMap<PathBuf, Directory>>>);

// A restore or copy can add a file and keep the folder's mtime, so the index
// is also read again after this long, even when the stamp still matches.
const REFRESH: Duration = Duration::from_secs(60);

struct Directory {
    stamp: SystemTime,
    read: Instant,
    // Whether each entry is a plain file. One in a folder inside the media root
    // is itself inside it, so only links need a check on every request.
    names: HashMap<i64, Vec<(PathBuf, bool)>>,
}

impl Directory {
    fn read(path: &PathBuf, stamp: SystemTime) -> std::io::Result<Self> {
        let mut names = HashMap::<i64, Vec<(PathBuf, bool)>>::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jpg"))
                && let Ok(id) = stem.split('_').next().unwrap_or_default().parse()
            {
                // This does not follow a link.
                let plain = entry.file_type().is_ok_and(|kind| kind.is_file());
                names.entry(id).or_default().push((entry.path(), plain));
            }
        }
        Ok(Self {
            stamp,
            read: Instant::now(),
            names,
        })
    }

    fn stale(&self, stamp: SystemTime) -> bool {
        self.stamp != stamp || self.read.elapsed() >= REFRESH
    }
}

/// The media route's file rule: the resolved target is a regular file inside
/// the media root. A folder, a dangling link or a link out of the root is not
/// an avatar the route would serve.
fn servable(media: &Path, path: &Path) -> bool {
    fs::canonicalize(path)
        .is_ok_and(|real| real.starts_with(media) && fs::metadata(&real).is_ok_and(|m| m.is_file()))
}

impl Avatars {
    pub async fn present(
        &self,
        root: PathBuf,
        keys: Vec<(i64, bool, ta_db::AvatarPhotos)>,
    ) -> Vec<bool> {
        let index = self.clone();
        tokio::task::spawn_blocking(move || {
            let Ok(mut cache) = index.0.lock() else {
                return Vec::new();
            };
            // `root` is the media folder's `avatars` child.
            let Some(media) = root.parent().and_then(|m| fs::canonicalize(m).ok()) else {
                return Vec::new();
            };
            let dirs = ["chats", "users"].map(|name| root.join(name));
            for (i, dir) in dirs.iter().enumerate() {
                if !keys
                    .iter()
                    .any(|&(_, private, _)| usize::from(private) == i)
                {
                    continue;
                }
                // The avatar route resolves the folder first and refuses one
                // that leads out of the media root, whatever its files point to.
                let contained = fs::canonicalize(dir).is_ok_and(|real| real.starts_with(&media));
                let stamp = fs::metadata(dir).and_then(|m| m.modified());
                let (true, Ok(stamp)) = (contained, stamp) else {
                    cache.remove(dir);
                    continue;
                };
                if cache.get(dir).is_none_or(|old| old.stale(stamp)) {
                    cache.remove(dir);
                    if let Ok(list) = Directory::read(dir, stamp) {
                        cache.insert(dir.clone(), list);
                    }
                }
            }
            keys.into_iter()
                .map(|(id, private, rule)| {
                    cache
                        .get(&dirs[usize::from(private)])
                        .and_then(|d| d.names.get(&id))
                        .is_some_and(|paths| {
                            paths
                                .iter()
                                .filter(|(p, _)| {
                                    p.file_name()
                                        .and_then(|n| n.to_str())
                                        .is_some_and(|n| rule.allows(n, id))
                                })
                                .any(|(p, plain)| *plain || servable(&media, p))
                        })
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use ta_db::AvatarPhotos;

    async fn shown(avatars: &Avatars, root: &Path, id: i64) -> bool {
        avatars
            .present(root.join("avatars"), vec![(id, true, AvatarPhotos::Any)])
            .await
            == [true]
    }

    #[tokio::test]
    async fn only_files_the_media_route_serves_are_advertised() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let users = root.join("avatars/users");
        fs::create_dir_all(&users).unwrap();
        let outside = tmp.path().join("outside.jpg");
        fs::write(&outside, b"jpg").unwrap();
        fs::create_dir(users.join("7_1.jpg")).unwrap();
        symlink(&outside, users.join("8_1.jpg")).unwrap();
        fs::write(root.join("inside.jpg"), b"jpg").unwrap();
        symlink(root.join("inside.jpg"), users.join("9_1.jpg")).unwrap();
        fs::write(users.join("10.jpg"), b"jpg").unwrap();
        let avatars = Avatars::default();
        assert!(
            !shown(&avatars, &root, 7).await,
            "a folder is not an avatar"
        );
        assert!(!shown(&avatars, &root, 8).await, "a link out of the root");
        assert!(shown(&avatars, &root, 9).await, "a link inside the root");
        assert!(shown(&avatars, &root, 10).await, "a legacy file");
    }

    // Each check resolves a path, which is slow on a network or union mount.
    // A list of 1000 chats asks for hundreds of them.
    #[tokio::test]
    async fn only_links_are_checked_on_every_request() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let users = root.join("avatars/users");
        fs::create_dir_all(users.join("9_1.jpg")).unwrap();
        fs::write(users.join("7_1.jpg"), b"jpg").unwrap();
        fs::write(root.join("inside.jpg"), b"jpg").unwrap();
        let outside = tmp.path().join("outside.jpg");
        fs::write(&outside, b"jpg").unwrap();
        let link = users.join("8_1.jpg");
        symlink(root.join("inside.jpg"), &link).unwrap();
        let avatars = Avatars::default();
        assert!(shown(&avatars, &root, 7).await);
        assert!(shown(&avatars, &root, 8).await);
        {
            let cache = avatars.0.lock().unwrap();
            let plain = |id| cache[&users].names[&id][0].1;
            assert!(plain(7), "a plain file is known from the listing");
            assert!(!plain(8), "a link is checked again");
            assert!(!plain(9), "a folder is no file");
        }
        // The listing stays valid while the link starts to lead out.
        let stamp = fs::metadata(&users).unwrap().modified().unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&outside, &link).unwrap();
        fs::File::open(&users).unwrap().set_modified(stamp).unwrap();
        assert!(!shown(&avatars, &root, 8).await, "a link out of the root");
        assert!(shown(&avatars, &root, 7).await);
    }

    #[tokio::test]
    async fn a_folder_linked_out_of_the_root_is_not_advertised() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        fs::create_dir_all(root.join("avatars")).unwrap();
        fs::write(root.join("inside.jpg"), b"jpg").unwrap();
        // The users folder leads out of the root; its file links back in.
        let away = tmp.path().join("away");
        fs::create_dir(&away).unwrap();
        symlink(root.join("inside.jpg"), away.join("7_1.jpg")).unwrap();
        symlink(&away, root.join("avatars/users")).unwrap();
        let avatars = Avatars::default();
        assert!(!shown(&avatars, &root, 7).await, "a folder out of the root");
        // A folder linked inside the root still serves its files.
        fs::remove_file(root.join("avatars/users")).unwrap();
        let kept = root.join("kept");
        fs::create_dir(&kept).unwrap();
        fs::write(kept.join("7_1.jpg"), b"jpg").unwrap();
        symlink(&kept, root.join("avatars/users")).unwrap();
        assert!(shown(&avatars, &root, 7).await, "a folder inside the root");
    }

    #[tokio::test]
    async fn the_index_expires_while_the_folder_stamp_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_owned();
        let users = root.join("avatars/users");
        fs::create_dir_all(&users).unwrap();
        let avatars = Avatars::default();
        assert!(!shown(&avatars, &root, 7).await);
        let stamp = fs::metadata(&users).unwrap().modified().unwrap();
        fs::write(users.join("7_1.jpg"), b"jpg").unwrap();
        // A restore that keeps the folder's mtime.
        fs::File::open(&users).unwrap().set_modified(stamp).unwrap();
        assert_eq!(fs::metadata(&users).unwrap().modified().unwrap(), stamp);
        assert!(!shown(&avatars, &root, 7).await);
        {
            let mut cache = avatars.0.lock().unwrap();
            let dir = cache.get_mut(&users).unwrap();
            dir.read = Instant::now().checked_sub(REFRESH).unwrap();
        }
        assert!(shown(&avatars, &root, 7).await);
    }
}
