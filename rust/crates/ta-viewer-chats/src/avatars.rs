use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

// The URL only advertises availability. The media route resolves the actual
// file again when serving it. Key the directory index on its modification time.
// Once the chat's account recorded photo ids, only those files count, as in
// the avatar route; with no record any cached file for the id counts.
#[derive(Clone, Default)]
pub(crate) struct Avatars(Arc<Mutex<HashMap<PathBuf, Directory>>>);

struct Directory {
    stamp: SystemTime,
    names: HashMap<i64, Vec<PathBuf>>,
}

impl Directory {
    fn read(path: &PathBuf, stamp: SystemTime) -> std::io::Result<Self> {
        let mut names = HashMap::<i64, Vec<PathBuf>>::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jpg"))
                && let Ok(id) = stem.split('_').next().unwrap_or_default().parse()
            {
                names.entry(id).or_default().push(entry.path());
            }
        }
        Ok(Self { stamp, names })
    }
}

impl Avatars {
    pub async fn present(&self, root: PathBuf, keys: Vec<(i64, bool, HashSet<i64>)>) -> Vec<bool> {
        let index = self.clone();
        tokio::task::spawn_blocking(move || {
            let Ok(mut cache) = index.0.lock() else {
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
                let Some(stamp) = fs::metadata(dir).and_then(|m| m.modified()).ok() else {
                    cache.remove(dir);
                    continue;
                };
                if cache.get(dir).is_none_or(|old| old.stamp != stamp) {
                    cache.remove(dir);
                    if let Ok(list) = Directory::read(dir, stamp) {
                        cache.insert(dir.clone(), list);
                    }
                }
            }
            keys.into_iter()
                .map(|(id, private, photos)| {
                    cache
                        .get(&dirs[usize::from(private)])
                        .and_then(|d| d.names.get(&id))
                        .is_some_and(|paths| {
                            paths
                                .iter()
                                .filter(|p| photos.is_empty() || recorded(p, id, &photos))
                                .any(|p| p.exists())
                        })
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }
}

// `{id}_{photo}.jpg` with a recorded photo id; the bare legacy `{id}.jpg`
// carries no photo id, so it never matches a record.
fn recorded(path: &std::path::Path, id: i64, photos: &HashSet<i64>) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".jpg"))
        .and_then(|stem| stem.strip_prefix(&format!("{id}_")))
        .and_then(|photo| photo.parse().ok())
        .is_some_and(|photo| photos.contains(&photo))
}
