//! The media route chooses a file. Search only needs to know whether one
//! exists, including legacy names. Reuse the listing of names until the
//! folder changes, and check each candidate on disk at lookup time, so a
//! restored symlink target shows without a folder change. Each chat keeps
//! the avatar route's account rule (ta_db::AvatarPhotos).
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// (private, chat id, account id) of one result's chat.
pub(super) type Key = (bool, i64, i32);

struct Listing {
    modified: SystemTime,
    read: Instant,
    ids: HashMap<i64, Vec<PathBuf>>,
}

// A restore or copy can add a file and keep the folder's mtime, so the
// listing is also read again after this long, even when the stamp matches.
const REFRESH: Duration = Duration::from_secs(60);

/// The media route's file rule: the resolved target is a regular file inside
/// the media root, so a link out of the root is not advertised.
fn servable(media: &Path, path: &Path) -> bool {
    std::fs::canonicalize(path).is_ok_and(|real| {
        real.starts_with(media) && std::fs::metadata(&real).is_ok_and(|m| m.is_file())
    })
}

#[derive(Clone)]
pub(super) struct Avatars {
    root: Arc<PathBuf>,
    folders: Arc<Mutex<HashMap<bool, Listing>>>,
}

impl Avatars {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root: Arc::new(root),
            folders: Default::default(),
        }
    }

    /// The keys with a servable avatar; each key carries the avatar route's
    /// rule for its account, so search advertises exactly what it serves.
    pub async fn lookup(self, wanted: HashMap<Key, ta_db::AvatarPhotos>) -> HashSet<Key> {
        if wanted.is_empty() {
            return HashSet::new();
        }
        tokio::task::spawn_blocking(move || {
            let mut folders = self.folders.lock().unwrap_or_else(|e| e.into_inner());
            // `root` is the media folder's `avatars` child.
            let Some(media) = self
                .root
                .parent()
                .and_then(|m| std::fs::canonicalize(m).ok())
            else {
                return HashSet::new();
            };
            for (private, folder) in [(true, "users"), (false, "chats")] {
                if !wanted.keys().any(|k| k.0 == private) {
                    continue;
                }
                let path = self.root.join(folder);
                // The avatar route resolves the folder first and refuses one
                // that leads out of the media root, whatever its files point to.
                let contained =
                    std::fs::canonicalize(&path).is_ok_and(|real| real.starts_with(&media));
                let modified = path.metadata().and_then(|m| m.modified());
                let (true, Ok(modified)) = (contained, modified) else {
                    folders.remove(&private);
                    continue;
                };
                if folders
                    .get(&private)
                    .is_some_and(|f| f.modified == modified && f.read.elapsed() < REFRESH)
                {
                    continue;
                }
                let Ok(files) = std::fs::read_dir(path) else {
                    folders.remove(&private);
                    continue;
                };
                let mut ids = HashMap::<i64, Vec<PathBuf>>::new();
                for file in files.flatten() {
                    let name = file.file_name();
                    if let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jpg"))
                        && let Ok(id) = stem.split('_').next().unwrap_or_default().parse::<i64>()
                    {
                        ids.entry(id).or_default().push(file.path());
                    }
                }
                folders.insert(
                    private,
                    Listing {
                        modified,
                        read: Instant::now(),
                        ids,
                    },
                );
            }
            // The check follows symlinks, so a dangling link counts only once
            // its target exists again, and only inside the media root.
            wanted
                .into_iter()
                .filter(|((private, id, _), rule)| {
                    folders
                        .get(private)
                        .and_then(|f| f.ids.get(id))
                        .is_some_and(|paths| {
                            paths.iter().any(|p| {
                                p.file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(|n| rule.allows(n, *id))
                                    && servable(&media, p)
                            })
                        })
                })
                .map(|(key, _)| key)
                .collect()
        })
        .await
        .unwrap_or_default()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lookup_checks_cached_candidates_on_disk() {
        let root = std::env::temp_dir().join(format!("ta-search-avatars-{}", std::process::id()));
        let chats = root.join("chats");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let target = elsewhere.join("a.jpg");
        std::os::unix::fs::symlink(&target, chats.join("8_45.jpg")).unwrap();
        let avatars = Avatars::new(root.clone());
        let wanted = || HashMap::from([((false, 8, 1), ta_db::AvatarPhotos::Any)]);
        assert!(avatars.clone().lookup(wanted()).await.is_empty());
        // Restoring the target leaves the avatars folder untouched.
        std::fs::write(&target, b"jpg").unwrap();
        assert_eq!(
            avatars.clone().lookup(wanted()).await,
            HashSet::from([(false, 8, 1)])
        );
        std::fs::remove_file(&target).unwrap();
        assert!(avatars.clone().lookup(wanted()).await.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_folder_linked_out_of_the_root_is_not_advertised() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(media.join("avatars")).unwrap();
        std::fs::write(media.join("inside.jpg"), b"jpg").unwrap();
        // The users folder leads out of the root; its file links back in.
        let away = tmp.path().join("away");
        std::fs::create_dir(&away).unwrap();
        std::os::unix::fs::symlink(media.join("inside.jpg"), away.join("7_1.jpg")).unwrap();
        std::os::unix::fs::symlink(&away, media.join("avatars/users")).unwrap();
        let avatars = Avatars::new(media.join("avatars"));
        let wanted = || HashMap::from([((true, 7, 1), ta_db::AvatarPhotos::Any)]);
        assert!(avatars.clone().lookup(wanted()).await.is_empty());
        // A folder linked inside the root still serves its files.
        std::fs::remove_file(media.join("avatars/users")).unwrap();
        let kept = media.join("kept");
        std::fs::create_dir(&kept).unwrap();
        std::fs::write(kept.join("7_1.jpg"), b"jpg").unwrap();
        std::os::unix::fs::symlink(&kept, media.join("avatars/users")).unwrap();
        assert_eq!(
            avatars.clone().lookup(wanted()).await,
            HashSet::from([(true, 7, 1)])
        );
    }

    // F020: a link to a file outside the media root is refused by the media
    // route, so search does not advertise it. F010: the listing expires even
    // when the folder's mtime stays the same.
    #[tokio::test]
    async fn lookup_follows_the_media_route_and_expires() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let users = media.join("avatars/users");
        std::fs::create_dir_all(&users).unwrap();
        let outside = tmp.path().join("outside.jpg");
        std::fs::write(&outside, b"jpg").unwrap();
        std::os::unix::fs::symlink(&outside, users.join("7_1.jpg")).unwrap();
        std::fs::create_dir(users.join("9_1.jpg")).unwrap();
        let avatars = Avatars::new(media.join("avatars"));
        let wanted = |id| HashMap::from([((true, id, 1), ta_db::AvatarPhotos::Any)]);
        assert!(avatars.clone().lookup(wanted(7)).await.is_empty());
        assert!(avatars.clone().lookup(wanted(9)).await.is_empty());
        let stamp = std::fs::metadata(&users).unwrap().modified().unwrap();
        std::fs::write(users.join("8_1.jpg"), b"jpg").unwrap();
        std::fs::File::open(&users)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert!(avatars.clone().lookup(wanted(8)).await.is_empty());
        avatars.folders.lock().unwrap().get_mut(&true).unwrap().read =
            Instant::now().checked_sub(REFRESH).unwrap();
        assert_eq!(
            avatars.clone().lookup(wanted(8)).await,
            HashSet::from([(true, 8, 1)])
        );
    }
}
