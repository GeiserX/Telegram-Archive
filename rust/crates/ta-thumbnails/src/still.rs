//! The 320 px still the backup saves for a file it has just stored, so the
//! viewer finds it in its cache instead of making it on first view.
use crate::{Failure, image, render};
use std::{
    future::Future,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use ta_export::media::StillCache;

/// How long a fetch of Telegram's own thumbnail may take, as one ffmpeg try.
pub const TELEGRAM_LIMIT: Duration = Duration::from_secs(15);

const IMAGES: [&str; 7] = ["jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff"];
const VIDEOS: [&str; 7] = ["mp4", "mkv", "avi", "mov", "webm", "m4v", "3gp"];

/// Save the still for `source`, a stored file below the media `root`, in
/// the viewer's cache. Pass `configured` from `THUMBNAIL_CACHE_DIR`.
///
/// `telegram` fetches Telegram's own thumbnail. It is polled only when the
/// cache has no still yet; a caller with no thumbnail passes a ready `None`.
/// When it gives nothing, an image is resized and a video gets a frame from
/// ffmpeg, with the viewer's limits. As in 9.x only a failed video logs a
/// warning: the viewer still makes the still on first view. Nothing here
/// touches the source.
pub async fn pregenerate(
    root: &Path,
    configured: Option<&Path>,
    source: &Path,
    telegram: impl Future<Output = Option<Vec<u8>>>,
) {
    let frame = |path: PathBuf| async move { crate::video(&path).await };
    pregenerate_with(root, configured, source, telegram, frame).await;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Image,
    Video,
    Other,
}

fn kind(name: &str) -> Kind {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if IMAGES.contains(&ext.as_str()) {
        Kind::Image
    } else if VIDEOS.contains(&ext.as_str()) {
        Kind::Video
    } else {
        Kind::Other
    }
}

/// The `/`-separated path of `source` below `root`, with at least one folder.
/// The backup stores below the resolved media folder, so its file names
/// may spell the root another way than the setting does: through a linked
/// folder, or on Windows as `\\?\C:\...` with long names for 8.3 ones.
fn relative(root: &Path, source: &Path) -> Option<String> {
    let resolved;
    let tail = match source.strip_prefix(root) {
        Ok(tail) => tail,
        Err(_) => {
            resolved = root.canonicalize().ok()?;
            source.strip_prefix(&resolved).ok()?
        }
    };
    let parts = tail
        .components()
        .map(|part| match part {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    (parts.len() >= 2).then(|| parts.join("/"))
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

async fn pregenerate_with<V, F>(
    root: &Path,
    configured: Option<&Path>,
    source: &Path,
    telegram: impl Future<Output = Option<Vec<u8>>>,
    frame: V,
) where
    V: FnOnce(PathBuf) -> F,
    F: Future<Output = Option<Vec<u8>>>,
{
    let Some(rel) = relative(root, source) else {
        log::debug!("Thumbnail pre-generation skipped a file outside a media folder");
        return;
    };
    let (root, configured) = (root.to_owned(), configured.map(Path::to_owned));
    // Nothing is created until there is a still to save.
    let state = blocking({
        let (root, configured, path, rel) = (
            root.clone(),
            configured.clone(),
            source.to_owned(),
            rel.clone(),
        );
        move || {
            if !path.exists() {
                return None;
            }
            Some(StillCache::find(&root, configured.as_deref()).is_some_and(|c| c.has(&rel)))
        }
    })
    .await
    .flatten();
    match state {
        Some(false) => {}
        Some(true) => return,
        None => {
            log::debug!("Thumbnail pre-generation found no stored file");
            return;
        }
    }
    let save = |bytes: Vec<u8>| {
        let (root, configured, rel) = (root.clone(), configured.clone(), rel.clone());
        blocking(move || {
            let cache = StillCache::open(&root, configured.as_deref())
                .ok_or_else(|| Failure::Other("the cache folder cannot be used".into()))?;
            cache.save(&rel, &bytes)?;
            Ok::<_, Failure>(cache.has(&rel))
        })
    };
    let kind = kind(&rel);
    let unsaved = |failure: Failure| {
        log::debug!("Thumbnail pre-generation could not write the cache");
        if kind == Kind::Video {
            failure.log_video();
        }
    };
    // Telegram's own thumbnail is the frame the sender saw, and cheaper
    // than decoding the video.
    if let Ok(Some(bytes)) = tokio::time::timeout(TELEGRAM_LIMIT, telegram).await {
        let decoded = {
            let Ok(_permit) = crate::IMAGE_DECODES.acquire().await else {
                return;
            };
            blocking(move || render(&bytes).ok()).await.flatten()
        };
        match decoded {
            Some(webp) => match save(webp).await {
                Some(Ok(false)) => {}
                Some(Err(failure)) => return unsaved(failure),
                Some(Ok(true)) | None => return,
            },
            None => log::debug!("Telegram's thumbnail did not decode"),
        }
    }
    let made = match kind {
        Kind::Image => {
            let Ok(_permit) = crate::IMAGE_DECODES.acquire().await else {
                return;
            };
            let path = source.to_owned();
            blocking(move || image(&path).ok()).await.flatten()
        }
        Kind::Video => {
            let Ok(_permit) = crate::VIDEO_DECODES.acquire().await else {
                return;
            };
            frame(source.to_owned()).await
        }
        Kind::Other => return,
    };
    match made {
        Some(webp) => match save(webp).await {
            Some(Err(failure)) => unsaved(failure),
            Some(Ok(false)) => unsaved(Failure::Other("the cache folder cannot be used".into())),
            Some(Ok(true)) | None => {}
        },
        None => log::debug!("Thumbnail pre-generation could not decode the file"),
    }
}

#[cfg(test)]
mod tests;
