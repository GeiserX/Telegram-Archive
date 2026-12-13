//! The media route chooses a file. Search only needs to know whether one
//! exists, including legacy names. Reuse the listing until the folder changes.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

struct Listing {
    modified: SystemTime,
    ids: HashSet<i64>,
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

    pub async fn lookup(self, mut wanted: HashSet<(bool, i64)>) -> HashSet<(bool, i64)> {
        if wanted.is_empty() {
            return wanted;
        }
        tokio::task::spawn_blocking(move || {
            let mut folders = self.folders.lock().unwrap_or_else(|e| e.into_inner());
            for (private, folder) in [(true, "users"), (false, "chats")] {
                if !wanted.iter().any(|k| k.0 == private) {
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
                let mut ids = HashSet::new();
                for file in files.flatten() {
                    let name = file.file_name();
                    if let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jpg"))
                        && let Ok(id) = stem.split('_').next().unwrap_or_default().parse::<i64>()
                        && !ids.contains(&id)
                        && file.path().is_file()
                    {
                        ids.insert(id);
                    }
                }
                folders.insert(private, Listing { modified, ids });
            }
            wanted.retain(|(private, id)| folders.get(private).is_some_and(|f| f.ids.contains(id)));
            wanted
        })
        .await
        .unwrap_or_default()
    }
}
