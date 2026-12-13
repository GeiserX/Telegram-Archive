//! The media route chooses a file. Search only needs to know whether one
//! exists, including legacy names. Reuse the listing of names until the
//! folder changes, and check each candidate on disk at lookup time, so a
//! restored symlink target shows without a folder change. Each chat keeps
//! the avatar route's account rule (ta_db::AvatarPhotos).
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// (private, chat id, account id) of one result's chat.
pub(super) type Key = (bool, i64, i32);

struct Listing {
    modified: SystemTime,
    ids: HashMap<i64, Vec<PathBuf>>,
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
            for (private, folder) in [(true, "users"), (false, "chats")] {
                if !wanted.keys().any(|k| k.0 == private) {
                    continue;
                }
                let path = self.root.join(folder);
                let Ok(modified) = path.metadata().and_then(|m| m.modified()) else {
                    folders.remove(&private);
                    continue;
                };
                if folders
                    .get(&private)
                    .is_some_and(|f| f.modified == modified)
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
                folders.insert(private, Listing { modified, ids });
            }
            // is_file follows symlinks, so a dangling link counts only once
            // its target exists again.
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
                                    && p.is_file()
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
}
