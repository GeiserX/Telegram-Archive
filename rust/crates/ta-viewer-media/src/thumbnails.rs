use super::*;
use image::{ImageFormat, ImageReader, imageops::FilterType};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io::Cursor,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    fs,
    process::Command,
    sync::{Mutex, Semaphore, watch},
    time::timeout,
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
    source: PathBuf,
    entry: PathBuf,
    dest: PathBuf,
    is_video: bool,
}

type Pending = watch::Receiver<Option<Option<PathBuf>>>;

pub(super) struct Cache {
    media: Option<PathBuf>,
    root: Option<PathBuf>,
    _temporary: Option<tempfile::TempDir>,
    images: Semaphore,
    videos: Semaphore,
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
impl Cache {
    pub(super) fn new(media: Option<&Path>, configured: Option<&Path>) -> Self {
        let mut temporary = None;
        let root = media.and_then(|media| {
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
            media: media.map(Path::to_path_buf),
            root,
            _temporary: temporary,
            images: Semaphore::new(8),
            videos: Semaphore::new(2),
            inflight: std::sync::Mutex::new(HashMap::new()),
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
    fn media_root(&self) -> Option<&Path> {
        self.media.as_deref()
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
        let _permit = if is_video { &self.videos } else { &self.images }
            .acquire()
            .await
            .ok()?;
        let success = if is_video {
            // Old 400px stills used only the stem. Only reuse an unambiguous one.
            let legacy = self.legacy_still(&entry, &dest).await;
            if let Some(still) = legacy
                && resize(still, dest.clone(), None).await.is_some()
            {
                Some(())
            } else if let Some(frame) = extract(&source).await {
                resize(source.clone(), dest.clone(), Some(frame)).await
            } else {
                None
            }
        } else {
            resize(source.clone(), dest.clone(), None).await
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
    /// The old 400px still for `entry`, unless another image or video in its
    /// chat folder shares the stem it was keyed by (9.x thumbnails.py:244-256).
    async fn legacy_still(&self, entry: &Path, dest: &Path) -> Option<PathBuf> {
        let root = self.root.as_deref()?;
        let rel = dest.strip_prefix(root.join("320")).ok()?;
        let still = root
            .join("400")
            .join(rel.with_extension("").with_extension("webp"));
        let still = files::contained(root, &still).await?;
        let name = entry.file_name()?.to_str()?;
        let prefix = format!("{}.", Path::new(name).file_stem()?.to_str()?);
        let media = self.media_root()?;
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

async fn resize(path: PathBuf, output: PathBuf, frame: Option<Vec<u8>>) -> Option<()> {
    tokio::task::spawn_blocking(move || {
        let bytes = if let Some(frame) = frame {
            frame
        } else {
            if path.metadata().ok()?.len() > 50 * 1024 * 1024 {
                return None;
            }
            std::fs::read(path).ok()?
        };
        let reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let decoder = reader.into_decoder().ok()?;
        let (w, h) = image::ImageDecoder::dimensions(&decoder);
        if u64::from(w) * u64::from(h) > 25_000_000 {
            return None;
        }
        let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
        if w > 320 || h > 320 {
            image = image.resize(320, 320, FilterType::Lanczos3)
        }
        let mut temp = tempfile::NamedTempFile::new_in(output.parent()?).ok()?;
        image
            .to_rgba8()
            .write_to(&mut temp, ImageFormat::WebP)
            .ok()?;
        temp.persist(output).ok()?;
        Some(())
    })
    .await
    .ok()
    .flatten()
}

async fn extract(source: &Path) -> Option<Vec<u8>> {
    for time in ["1", "0"] {
        let output = Command::new("ffmpeg")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi",
                "-max_pixels",
                "25000000",
                "-ss",
                time,
                "-i",
            ])
            .arg(source)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=trunc(iw*sar):ih,setsar=1,scale=320:320:force_original_aspect_ratio=decrease",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "pipe:1",
            ])
            .output();
        if let Ok(Ok(out)) = timeout(Duration::from_secs(15), output).await
            && out.status.success()
            && !out.stdout.is_empty()
        {
            return Some(out.stdout);
        }
    }
    None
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
    let (source, entry) = files::locate(root, row.path.as_deref(), chat.id, async |path: &Path| {
        app.owns(&chat, root, path).await
    })
    .await
    .ok_or_else(unavailable)?;
    let dest = app
        .thumbs
        .destination(&relative)
        .await
        .ok_or_else(unavailable)?;
    let job = Job {
        source,
        entry,
        dest,
        is_video,
    };
    let path = app.thumbs.get(job).await.ok_or_else(unavailable)?;
    files::serve(&path, &headers, "image/webp", None, files::PRIVATE).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        let dest = cache.destination(Path::new("7/clip.mp4")).await.unwrap();
        (tmp, cache, media.join("7/clip.mp4"), dest)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_still_checks_the_chat_folder_not_the_shared_target() {
        let (_tmp, cache, entry, dest) = deduplicated(None).await;
        assert!(cache.legacy_still(&entry, &dest).await.is_some());
        for sibling in ["clip.webm", "clip.JPG"] {
            let (_tmp, cache, entry, dest) = deduplicated(Some(sibling)).await;
            assert_eq!(cache.legacy_still(&entry, &dest).await, None, "{sibling}");
        }
        // A sibling that only shares a longer stem is a different file.
        let (_tmp, cache, entry, dest) = deduplicated(Some("clip.old.webm")).await;
        assert!(cache.legacy_still(&entry, &dest).await.is_some());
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
        let quick = timeout(Duration::from_secs(5), quick).await;
        assert_eq!(quick.ok().flatten(), Some(PathBuf::from("quick")));
        release.add_permits(1);
        assert_eq!(slow.await.unwrap(), Some(PathBuf::from("slow")));
    }

    #[tokio::test]
    #[ignore = "requires local ffmpeg binary"]
    async fn short_video_first_frame() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("sample.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=128x64:d=0.2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&source)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let frame = extract(&source).await.unwrap();
        let img = image::load_from_memory(&frame).unwrap();
        assert_eq!((img.width(), img.height()), (320, 160));
    }

    #[tokio::test]
    #[ignore = "requires local ffmpeg binary"]
    async fn anamorphic_video_keeps_display_aspect() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("anamorphic.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=720x576:d=0.2",
                "-vf",
                "setsar=64/45",
                "-c:v",
                "mpeg4",
            ])
            .arg(&source)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let frame = extract(&source).await.unwrap();
        let img = image::load_from_memory(&frame).unwrap();
        // 720x576 at 64:45 displays as 1024x576 (16:9), so it fits as 320x180.
        assert_eq!((img.width(), img.height()), (320, 180));
    }
}
