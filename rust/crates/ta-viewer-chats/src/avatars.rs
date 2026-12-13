use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

// The URL only advertises availability. The media route resolves the actual
// file again when serving it. Key the directory index on its modification time.
// Each key carries the avatar route's rule for that account (ta_db::AvatarPhotos),
// so the list advertises exactly the files the route would serve.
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
                .map(|(id, private, rule)| {
                    cache
                        .get(&dirs[usize::from(private)])
                        .and_then(|d| d.names.get(&id))
                        .is_some_and(|paths| {
                            paths
                                .iter()
                                .filter(|p| {
                                    p.file_name()
                                        .and_then(|n| n.to_str())
                                        .is_some_and(|n| rule.allows(n, id))
                                })
                                .any(|p| p.exists())
                        })
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }
}
