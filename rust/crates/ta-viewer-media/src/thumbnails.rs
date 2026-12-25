use super::*;
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io::Write,
    time::{Duration, Instant},
};
use ta_thumbnails::Failure;
use tokio::{
    fs,
    sync::{Mutex, watch},
};

fn kind(extension: &str) -> Option<bool> {
    match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tiff" => Some(false),
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "m4v" | "3gp" => Some(true),
        _ => None,
    }
}
pub(super) fn video(path: &Path) -> Option<bool> {
    kind(path.extension()?.to_str()?)
}

/// One thumbnail to make: the file to decode, the entry naming it in its chat
/// folder (the same file unless it links into `_shared`), and the cache file.
pub(super) struct Job {
    media: PathBuf,
    source: PathBuf,
    entry: PathBuf,
    dest: PathBuf,
    is_video: bool,
}

type Pending = watch::Receiver<Option<Option<PathBuf>>>;

pub(super) struct Cache {
    configured: Option<PathBuf>,
    state: std::sync::Mutex<HashMap<PathBuf, (PathBuf, Option<tempfile::TempDir>)>>,
    // One shared generation per destination, as in 9.x. Waiters only watch it,
    // so a cancelled request never stops or repeats the work.
    inflight: std::sync::Mutex<HashMap<PathBuf, Pending>>,
    failed: Mutex<HashMap<PathBuf, Instant>>,
}

/// Removes a destination's in-flight entry when its task ends, also on a panic.
struct Done(Arc<Cache>, PathBuf);
impl Drop for Done {
    fn drop(&mut self) {
        self.0.pending().remove(&self.1);
    }
}
fn open_cache(
    media: &Path,
    configured: Option<&Path>,
) -> Option<(PathBuf, Option<tempfile::TempDir>)> {
    let dir = ta_export::media::thumbnail_cache_dir(media, configured);
    if std::fs::create_dir_all(&dir).is_ok()
        && let Ok(path) = dir.canonicalize()
        && (configured.is_some() || path.starts_with(media))
        && tempfile::tempfile_in(&path).is_ok()
    {
        return Some((path, None));
    }
    let temporary = tempfile::tempdir().ok()?;
    let path = temporary.path().canonicalize().ok()?;
    Some((path, Some(temporary)))
}
impl Cache {
    pub(super) fn new(media: Option<&Path>, configured: Option<&Path>) -> Self {
        let mut initial = HashMap::new();
        if let Some(media) = media
            && let Some(entry) = open_cache(media, configured)
        {
            initial.insert(media.to_path_buf(), entry);
        }
        Self {
            configured: configured.map(Path::to_path_buf),
            state: std::sync::Mutex::new(initial),
            inflight: std::sync::Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
        }
    }
    fn cache_root(&self, media: &Path) -> Option<PathBuf> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((path, _)) = guard.get(media) {
            return Some(path.clone());
        }
        let created = open_cache(media, self.configured.as_deref())?;
        let path = created.0.clone();
        guard.insert(media.to_path_buf(), created);
        Some(path)
    }
    async fn destination(&self, media: &Path, rel: &Path) -> Option<PathBuf> {
        let root = self.cache_root(media)?;
        let mut dir = root;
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
            hex::encode(Sha256::digest(file))
        } else {
            file.to_owned()
        };
        Some(dir.join(format!("{name}.webp")))
    }
    fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Pending>> {
        self.inflight.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// The thumbnail for `job`, made at most once at a time per destination.
    pub(super) async fn get(self: &Arc<Self>, job: Job) -> Option<PathBuf> {
        let cache = self.clone();
        let dest = job.dest.clone();
        self.shared(dest, async move { cache.generate(job).await })
            .await
    }
    /// Waits for the one task making `dest`, starting `work` as that task when
    /// none runs. The task, and the decode permit it holds, outlive any waiter.
    async fn shared<F>(self: &Arc<Self>, dest: PathBuf, work: F) -> Option<PathBuf>
    where
        F: Future<Output = Option<PathBuf>> + Send + 'static,
    {
        let mut pending = {
            let mut map = self.pending();
            if let Some(pending) = map.get(&dest) {
                pending.clone()
            } else {
                let (sender, pending) = watch::channel(None);
                map.insert(dest.clone(), pending.clone());
                let done = Done(self.clone(), dest);
                tokio::spawn(async move {
                    let result = work.await;
                    sender.send_replace(Some(result));
                    drop(done);
                });
                pending
            }
        };
        let result = pending.wait_for(Option::is_some).await.ok()?.clone();
        result.flatten()
    }
    async fn generate(&self, job: Job) -> Option<PathBuf> {
        let Job {
            media,
            source,
            entry,
            dest,
            is_video,
        } = job;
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
        // The backup and the listener make stills in this process too.
        let _permit = if is_video {
            &ta_thumbnails::VIDEO_DECODES
        } else {
            &ta_thumbnails::IMAGE_DECODES
        }
        .acquire()
        .await
        .ok()?;
        let success = if is_video {
            // Old 400px stills used only the stem. Only reuse an unambiguous one.
            let legacy = self.legacy_still(&media, &entry, &dest).await;
            if let Some(still) = legacy
                && save(still, dest.clone(), false).await.is_ok()
            {
                true
            } else {
                save(source.clone(), dest.clone(), true)
                    .await
                    .inspect_err(Failure::log_video)
                    .is_ok()
            }
        } else {
            save(source.clone(), dest.clone(), false)
                .await
                .inspect_err(Failure::log_image)
                .is_ok()
        };
        if !success {
            let mut failed = self.failed.lock().await;
            if failed.len() >= 1024 {
                failed.clear()
            }
            failed.insert(source, Instant::now());
            return None;
        }
        Some(dest)
    }
    /// The old 400px still for `entry`, unless another image or video in its
    /// chat folder shares the stem it was keyed by (9.x thumbnails.py:244-256).
    async fn legacy_still(&self, media: &Path, entry: &Path, dest: &Path) -> Option<PathBuf> {
        let root = self.cache_root(media)?;
        let rel = dest.strip_prefix(root.join("320")).ok()?;
        let still = root
            .join("400")
            .join(rel.with_extension("").with_extension("webp"));
        let still = files::contained(&root, &still).await?;
        let name = entry.file_name()?.to_str()?;
        let prefix = format!("{}.", Path::new(name).file_stem()?.to_str()?);
        let folder = fs::canonicalize(entry.parent()?).await.ok()?;
        if !folder.starts_with(media) {
            return None;
        }
        let mut entries = fs::read_dir(folder).await.ok()?;
        while let Some(sibling) = entries.next_entry().await.ok()? {
            let sibling = sibling.file_name();
            let Some(sibling) = sibling.to_str() else {
                continue;
            };
            if sibling != name
                && sibling
                    .strip_prefix(&prefix)
                    .is_some_and(|ext| kind(ext).is_some())
            {
                return None;
            }
        }
        Some(still)
    }
}

async fn save(path: PathBuf, output: PathBuf, video: bool) -> std::result::Result<(), Failure> {
    let bytes = if video {
        ta_thumbnails::frame(&path).await?
    } else {
        blocking(move || ta_thumbnails::image(&path)).await?
    };
    blocking(move || {
        let folder = output.parent().unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(folder)?;
        temp.write_all(&bytes)?;
        temp.persist(output).map_err(|e| e.error)?;
        Ok(())
    })
    .await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::result::Result<T, Failure> + Send + 'static,
) -> std::result::Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|_| Err(Failure::Other("the decoder stopped".into())))
}

fn unavailable() -> Error {
    missing("Thumbnail not available")
}
pub(super) async fn thumbnail(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params((size, reference, key)): Params<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let chat = app.chat(&user, &reference).await?;
    let size = integer("path", "size", &size)?;
    let root = app.download_root(&user)?;
    let row = app.row(&chat, &key).await?;
    if !matches!(size, 200 | 320 | 400) {
        return Err(unavailable());
    }
    let relative = files::relative(&root, row.path.as_deref().ok_or_else(unavailable)?)
        .ok_or_else(unavailable)?;
    if relative.components().count() < 2 {
        return Err(unavailable());
    }
    let is_video = video(&relative).ok_or_else(unavailable)?;
    let (source, entry) = files::locate(
        &root,
        row.path.as_deref(),
        chat.id,
        async |stored: &Path, fallback: &Path, file: &Path| {
            app.confirms(&chat, &root, stored, fallback, file).await
        },
    )
    .await
    .ok_or_else(unavailable)?;
    let dest = app
        .thumbs
        .destination(&root, &relative)
        .await
        .ok_or_else(unavailable)?;
    let job = Job {
        media: root.to_path_buf(),
        source,
        entry,
        dest,
        is_video,
    };
    let path = app.thumbs.get(job).await.ok_or_else(unavailable)?;
    files::serve(
        &path,
        &headers,
        method == Method::HEAD,
        "image/webp",
        None,
        files::PRIVATE,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    /// The backup saves a downloaded file's still where the viewer looks for
    /// it, with THUMBNAIL_CACHE_DIR unset, set with spaces around it, or blank.
    #[tokio::test]
    async fn backup_and_viewer_resolve_one_cache_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let backup = tmp.path().join("backups");
        std::fs::create_dir_all(backup.join("media/7")).unwrap();
        let thumbs = tmp.path().join("thumbs");
        for configured in [
            None,
            Some(format!("  {}  ", thumbs.display())),
            Some(" ".into()),
        ] {
            let mut env = vec![("BACKUP_PATH".to_owned(), backup.display().to_string())];
            if let Some(value) = configured {
                env.push(("THUMBNAIL_CACHE_DIR".to_owned(), value));
            }
            let lookup = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
            let options = crate::options(lookup("BACKUP_PATH").map(Into::into), lookup);
            let media = options.media_root.canonicalize().unwrap();
            let viewer = Cache::new(Some(&media), options.thumbnail_cache.as_deref())
                .destination(&media, Path::new("7/clip.mp4"))
                .await
                .unwrap();
            let config = ta_config::Config::from_map(env.clone()).unwrap();
            let saved = ta_export::media::StillCache::open(
                &config.media_path,
                config.thumbnail_cache.as_deref(),
            )
            .unwrap();
            assert_eq!(viewer, saved.path().join("320/7/clip.mp4.webp"));
        }
    }

    /// The lines of one request for chat 7's `name`, asked for twice: a file
    /// that failed is not tried, and not logged, again for five minutes.
    async fn lines(name: &str, content: &[u8], len: Option<u64>) -> Vec<String> {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(media.join("7")).unwrap();
        let source = media.join("7").join(name);
        std::fs::write(&source, content).unwrap();
        if let Some(len) = len {
            let file = std::fs::File::options().write(true).open(&source).unwrap();
            file.set_len(len).unwrap();
        }
        let cache = Arc::new(Cache::new(Some(&media), None));
        let dest = cache
            .destination(&media, &Path::new("7").join(name))
            .await
            .unwrap();
        let log = ta_say::capture();
        for _ in 0..2 {
            let job = Job {
                media: media.clone(),
                source: source.clone(),
                entry: source.clone(),
                dest: dest.clone(),
                is_video: false,
            };
            assert!(cache.get(job).await.is_none());
        }
        log.take()
    }

    #[tokio::test]
    async fn an_image_without_a_thumbnail_logs_the_reason_once() {
        let said = |text: &str| {
            [format!(
                "WARNING - telegram_archive.web.thumbnails - {text}"
            )]
        };
        assert_eq!(
            lines("Ana Lopez.png", b"not a picture", None).await,
            said("Thumbnail generation failed: the image format is not supported")
        );
        assert_eq!(
            lines("a.png", b"", Some(50 * 1024 * 1024 + 1)).await,
            said("Source too large for thumbnail (52428801 bytes)")
        );
        let mut wide = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_luma8(5001, 5000)
            .write_to(&mut wide, image::ImageFormat::Png)
            .unwrap();
        assert_eq!(
            lines("b.png", wide.get_ref(), None).await,
            said("Source too large for thumbnail (25005000 pixels)")
        );
    }

    /// A media root with chat 7's `clip.mp4` linking into `_shared`, and an
    /// old 400px still keyed by its stem.
    #[cfg(unix)]
    async fn deduplicated(
        sibling: Option<&str>,
    ) -> (tempfile::TempDir, Arc<Cache>, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().canonicalize().unwrap();
        for dir in ["7", "_shared", ".thumbs/400/7"] {
            std::fs::create_dir_all(media.join(dir)).unwrap();
        }
        std::fs::write(media.join("_shared/abc.mp4"), "video").unwrap();
        std::fs::write(media.join(".thumbs/400/7/clip.webp"), "still").unwrap();
        std::os::unix::fs::symlink(media.join("_shared/abc.mp4"), media.join("7/clip.mp4"))
            .unwrap();
        if let Some(name) = sibling {
            std::fs::write(media.join("7").join(name), "sibling").unwrap();
        }
        let cache = Arc::new(Cache::new(Some(&media), None));
        let dest = cache
            .destination(&media, Path::new("7/clip.mp4"))
            .await
            .unwrap();
        (tmp, cache, media, dest)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_still_checks_the_chat_folder_not_the_shared_target() {
        let (_tmp, cache, media, dest) = deduplicated(None).await;
        let entry = media.join("7/clip.mp4");
        assert!(cache.legacy_still(&media, &entry, &dest).await.is_some());
        for sibling in ["clip.webm", "clip.JPG"] {
            let (_tmp, cache, media, dest) = deduplicated(Some(sibling)).await;
            let entry = media.join("7/clip.mp4");
            assert_eq!(
                cache.legacy_still(&media, &entry, &dest).await,
                None,
                "{sibling}"
            );
        }
        // A sibling that only shares a longer stem is a different file.
        let (_tmp, cache, media, dest) = deduplicated(Some("clip.old.webm")).await;
        let entry = media.join("7/clip.mp4");
        assert!(cache.legacy_still(&media, &entry, &dest).await.is_some());
    }

    #[tokio::test]
    async fn one_generation_per_destination_outlives_cancelled_waiters() {
        let cache = Arc::new(Cache::new(None, None));
        let runs = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let dest = PathBuf::from("a.webp");
        let mut waiters = Vec::new();
        for _ in 0..5 {
            let (cache, runs, release, dest) =
                (cache.clone(), runs.clone(), release.clone(), dest.clone());
            waiters.push(tokio::spawn(async move {
                let work = async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    release.acquire().await.unwrap().forget();
                    Some(PathBuf::from("made"))
                };
                cache.shared(dest, work).await
            }));
        }
        // Every waiter has asked and every task started has begun its work.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        for waiter in waiters.drain(1..) {
            waiter.abort();
        }
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(cache.pending().len(), 1);
        release.add_permits(100);
        let kept = waiters.pop().unwrap().await.unwrap();
        assert_eq!(kept, Some(PathBuf::from("made")));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        while !cache.pending().is_empty() {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_slow_destination_does_not_hold_up_another() {
        let cache = Arc::new(Cache::new(None, None));
        let release = Arc::new(Semaphore::new(0));
        let slow = {
            let (cache, release) = (cache.clone(), release.clone());
            tokio::spawn(async move {
                let work = async move {
                    release.acquire().await.unwrap().forget();
                    Some(PathBuf::from("slow"))
                };
                cache.shared("a.webp".into(), work).await
            })
        };
        while cache.pending().is_empty() {
            tokio::task::yield_now().await;
        }
        let quick = cache.shared("b.webp".into(), async { Some(PathBuf::from("quick")) });
        let quick = tokio::time::timeout(Duration::from_secs(5), quick).await;
        assert_eq!(quick.ok().flatten(), Some(PathBuf::from("quick")));
        release.add_permits(1);
        assert_eq!(slow.await.unwrap(), Some(PathBuf::from("slow")));
    }
}
