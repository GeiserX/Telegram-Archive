use super::*;
use sha2::{Digest, Sha256};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::Write,
    time::{Duration, Instant},
};
use tokio::{
    fs,
    sync::{Mutex, Semaphore},
};

pub(super) fn video(path: &Path) -> Option<bool> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tiff" => Some(false),
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "m4v" | "3gp" => Some(true),
        _ => None,
    }
}
pub(super) struct Cache {
    root: Option<PathBuf>,
    _temporary: Option<tempfile::TempDir>,
    images: Semaphore,
    videos: Semaphore,
    // Stripe locks bound memory while collapsing simultaneous cold requests.
    locks: [Mutex<()>; 64],
    failed: Mutex<HashMap<PathBuf, Instant>>,
}
impl Cache {
    pub(super) fn new(root: Option<&Path>, configured: Option<&Path>) -> Self {
        let mut temporary = None;
        let root = root.and_then(|media| {
            let dir = configured
                .map(Path::to_path_buf)
                .unwrap_or_else(|| media.join(".thumbs"));
            if std::fs::create_dir_all(&dir).is_ok()
                && let Ok(path) = dir.canonicalize()
                && (configured.is_some() || path.starts_with(media))
                && tempfile::tempfile_in(&path).is_ok()
            {
                return Some(path);
            }
            temporary = tempfile::tempdir().ok();
            temporary.as_ref()?.path().canonicalize().ok()
        });
        Self {
            root,
            _temporary: temporary,
            images: Semaphore::new(8),
            videos: Semaphore::new(2),
            locks: std::array::from_fn(|_| Mutex::new(())),
            failed: Mutex::new(HashMap::new()),
        }
    }
    async fn destination(&self, rel: &Path) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        let mut dir = root.to_owned();
        for segment in Path::new("320").iter().chain(rel.parent()?.iter()) {
            dir.push(segment);
            if let Err(err) = fs::create_dir(&dir).await
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return None;
            }
            if !fs::symlink_metadata(&dir).await.ok()?.is_dir() {
                return None;
            }
        }
        let file = rel.file_name()?.to_str()?;
        let name = if file.len() > 250 {
            format!("{:x}", Sha256::digest(file))
        } else {
            file.to_owned()
        };
        Some(dir.join(format!("{name}.webp")))
    }
    async fn generate(&self, source: PathBuf, dest: PathBuf, is_video: bool) -> Option<PathBuf> {
        let mut hash = DefaultHasher::new();
        dest.hash(&mut hash);
        let _lock = self.locks[hash.finish() as usize % self.locks.len()]
            .lock()
            .await;
        if let Ok(metadata) = fs::symlink_metadata(&dest).await {
            return metadata.is_file().then_some(dest);
        }
        if self
            .failed
            .lock()
            .await
            .get(&source)
            .is_some_and(|time| time.elapsed() < Duration::from_secs(300))
        {
            return None;
        }
        let _permit = if is_video { &self.videos } else { &self.images }
            .acquire()
            .await
            .ok()?;
        let success = if is_video {
            // Old 400px stills used only the stem. Only reuse an unambiguous one.
            let legacy = self.legacy_still(&source, &dest).await;
            if let Some(still) = legacy
                && save(still, dest.clone(), false).await.is_some()
            {
                Some(())
            } else {
                save(source.clone(), dest.clone(), true).await
            }
        } else {
            save(source.clone(), dest.clone(), false).await
        };
        if success.is_none() {
            let mut failed = self.failed.lock().await;
            if failed.len() >= 1024 {
                failed.clear()
            }
            failed.insert(source, Instant::now());
            return None;
        }
        Some(dest)
    }
    async fn legacy_still(&self, source: &Path, dest: &Path) -> Option<PathBuf> {
        let root = self.root.as_deref()?;
        let rel = dest.strip_prefix(root.join("320")).ok()?;
        let still = root
            .join("400")
            .join(rel.with_extension("").with_extension("webp"));
        let still = files::contained(root, &still).await?;
        let mut entries = fs::read_dir(source.parent()?).await.ok()?;
        while let Some(entry) = entries.next_entry().await.ok()? {
            let candidate = entry.path();
            if candidate != source
                && candidate.file_stem() == source.file_stem()
                && video(&candidate).is_some()
            {
                return None;
            }
        }
        Some(still)
    }
}

async fn save(path: PathBuf, output: PathBuf, video: bool) -> Option<()> {
    let bytes = if video {
        ta_thumbnails::video(&path).await?
    } else {
        tokio::task::spawn_blocking(move || ta_thumbnails::image(&path))
            .await
            .ok()??
    };
    tokio::task::spawn_blocking(move || {
        let mut temp = tempfile::NamedTempFile::new_in(output.parent()?).ok()?;
        temp.write_all(&bytes).ok()?;
        temp.persist(output).ok()?;
        Some(())
    })
    .await
    .ok()?
}

fn unavailable() -> Error {
    missing("Thumbnail not available")
}
pub(super) async fn thumbnail(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params((size, reference, key)): Params<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let chat = app.chat(&user, &reference).await?;
    let size = integer("path", "size", &size)?;
    let root = app.download_root(&user)?;
    let row = app.row(&chat, &key).await?;
    if !matches!(size, 200 | 320 | 400) {
        return Err(unavailable());
    }
    let relative = files::relative(root, row.path.as_deref().ok_or_else(unavailable)?)
        .ok_or_else(unavailable)?;
    if relative.components().count() < 2 {
        return Err(unavailable());
    }
    let is_video = video(&relative).ok_or_else(unavailable)?;
    let source = files::resolve(root, row.path.as_deref())
        .await
        .ok_or_else(unavailable)?;
    let dest = app
        .thumbs
        .destination(&relative)
        .await
        .ok_or_else(unavailable)?;
    // Cancellation of a client must not release the decode permit early.
    let path = tokio::spawn(async move { app.thumbs.generate(source, dest, is_video).await })
        .await
        .ok()
        .flatten()
        .ok_or_else(unavailable)?;
    files::serve(&path, &headers, "image/webp", None, files::PRIVATE).await
}
