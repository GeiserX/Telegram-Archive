// Ports of 9.14.2's tests/test_pre_generate_thumbnail.py and the cache half
// of tests/test_video_thumb_source.py. The thumbnail choice is tested in
// ta-telegram, beside Download::video_thumb.
use super::*;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use std::{
    cell::Cell,
    fs,
    future::{pending, ready},
    io::Cursor,
};

fn encoded(img: DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

fn jpeg(w: u32, h: u32) -> Vec<u8> {
    encoded(
        DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb([255, 0, 0]))),
        ImageFormat::Jpeg,
    )
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn still(root: &Path, rel: &str) -> PathBuf {
    root.join(".thumbs/320").join(format!("{rel}.webp"))
}

fn size(path: &Path) -> (u32, u32) {
    let img = image::load_from_memory(&fs::read(path).unwrap()).unwrap();
    (img.width(), img.height())
}

fn none() -> std::future::Ready<Option<Vec<u8>>> {
    ready(None)
}

/// A frame source that records whether ffmpeg would have run.
fn frame(
    calls: &Cell<usize>,
    bytes: Option<Vec<u8>>,
) -> impl FnOnce(PathBuf) -> std::future::Ready<Option<Vec<u8>>> + '_ {
    move |_| {
        calls.set(calls.get() + 1);
        ready(bytes)
    }
}

async fn run(root: &Path, source: &Path) {
    pregenerate(root, None, source, none()).await;
}

#[tokio::test]
async fn generates_thumbnail_for_valid_image() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/photo.jpg");
    write(&source, &jpeg(300, 300));
    run(tmp.path(), &source).await;
    let dest = still(tmp.path(), "chat1/photo.jpg");
    assert_eq!(&fs::read(&dest).unwrap()[8..12], b"WEBP");
    let (w, h) = size(&dest);
    assert!(w <= 320 && h <= 320);
}

#[tokio::test]
async fn skips_non_image_extension() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/document.pdf");
    write(&source, b"not an image");
    run(tmp.path(), &source).await;
    assert!(!still(tmp.path(), "chat1/document.pdf").exists());
}

#[tokio::test]
async fn skips_nonexistent_source() {
    let tmp = tempfile::tempdir().unwrap();
    run(tmp.path(), &tmp.path().join("chat1/missing.jpg")).await;
    assert!(!tmp.path().join(".thumbs").exists());
}

#[tokio::test]
async fn skips_file_exceeding_size_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/huge.jpg");
    write(&source, &jpeg(300, 300));
    // Past the 50 MB byte gate. The tail is zeros, so a decoder that ignored
    // the gate would still read the valid JPEG at its start.
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_len(51 * 1024 * 1024)
        .unwrap();
    run(tmp.path(), &source).await;
    assert!(!still(tmp.path(), "chat1/huge.jpg").exists());
}

#[tokio::test]
async fn skips_source_outside_media_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir(&root).unwrap();
    let outside = tmp.path().join("outside/photo.jpg");
    write(&outside, &jpeg(300, 300));
    run(&root, &outside).await;
    assert!(!root.join(".thumbs").exists());
}

#[tokio::test]
async fn skips_if_thumbnail_already_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/photo.png");
    write(&source, &jpeg(300, 300));
    let dest = still(tmp.path(), "chat1/photo.png");
    write(&dest, b"existing");
    run(tmp.path(), &source).await;
    assert_eq!(fs::read(&dest).unwrap(), b"existing");
}

#[tokio::test]
async fn handles_nested_folder_structure() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("deep/nested/dir/img.png");
    let png = DynamicImage::ImageRgb8(RgbImage::from_pixel(300, 300, Rgb([255, 0, 0])));
    write(&source, &encoded(png, ImageFormat::Png));
    run(tmp.path(), &source).await;
    assert!(still(tmp.path(), "deep/nested/dir/img.png").exists());
}

#[tokio::test]
async fn handles_corrupt_image_gracefully() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/corrupt.jpg");
    write(&source, b"not a valid image file content");
    run(tmp.path(), &source).await;
    assert!(!still(tmp.path(), "chat1/corrupt.jpg").exists());
}

#[tokio::test]
async fn video_extension_routes_to_video_generator() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/clip.mp4");
    write(&source, b"fake-video-bytes");
    let seen = Cell::new(None);
    let webp = render(&jpeg(640, 360)).unwrap();
    pregenerate_with(tmp.path(), None, &source, none(), |path| {
        seen.set(Some(path));
        ready(Some(webp))
    })
    .await;
    assert_eq!(seen.take().as_deref(), Some(source.as_path()));
    assert_eq!(size(&still(tmp.path(), "chat1/clip.mp4")), (320, 180));
}

#[tokio::test]
async fn video_skipped_when_thumbnail_already_cached() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/clip.mp4");
    write(&source, b"fake-video-bytes");
    let dest = still(tmp.path(), "chat1/clip.mp4");
    write(&dest, b"existing");
    let calls = Cell::new(0);
    pregenerate_with(tmp.path(), None, &source, none(), frame(&calls, None)).await;
    assert_eq!(calls.get(), 0);
    assert_eq!(fs::read(&dest).unwrap(), b"existing");
}

#[tokio::test]
async fn real_video_end_to_end() {
    // 9.x skips this without ffmpeg on PATH, and so does this port.
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/real.mp4");
    fs::create_dir(tmp.path().join("chat1")).unwrap();
    let Ok(built) = std::process::Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc=duration=2:size=64x64:rate=10")
        .arg(&source)
        .status()
    else {
        return;
    };
    assert!(built.success());
    run(tmp.path(), &source).await;
    let (w, _) = size(&still(tmp.path(), "chat1/real.mp4"));
    assert!(w <= 320);
}

// The cache half of test_video_thumb_source.py: Telegram's thumbnail first,
// the local still second.

async fn telegram(tmp: &Path, bytes: Vec<u8>) -> usize {
    let source = tmp.join("chat1/video.mp4");
    write(&source, b"video");
    let calls = Cell::new(0);
    pregenerate_with(tmp, None, &source, ready(Some(bytes)), frame(&calls, None)).await;
    calls.get()
}

#[tokio::test]
async fn a_writes_the_server_thumb_at_320_from_rgb() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(telegram(tmp.path(), jpeg(640, 360)).await, 0);
    assert_eq!(size(&still(tmp.path(), "chat1/video.mp4")), (320, 180));
}

#[tokio::test]
async fn a_writes_the_server_thumb_at_320_from_grayscale() {
    let tmp = tempfile::tempdir().unwrap();
    let gray = DynamicImage::ImageLuma8(image::GrayImage::from_pixel(640, 360, image::Luma([90])));
    assert_eq!(
        telegram(tmp.path(), encoded(gray, ImageFormat::Jpeg)).await,
        0
    );
    assert_eq!(size(&still(tmp.path(), "chat1/video.mp4")), (320, 180));
}

#[tokio::test]
async fn a_failure_leaves_the_cache_for_b() {
    let tmp = tempfile::tempdir().unwrap();
    // Bytes that do not decode are a failed thumbnail: ffmpeg runs next.
    assert_eq!(telegram(tmp.path(), b"not a thumbnail".to_vec()).await, 1);
    assert!(!still(tmp.path(), "chat1/video.mp4").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn failed_webp_write_leaves_no_partial_thumbnail() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join(".thumbs/320/chat1");
    fs::create_dir_all(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    let calls = telegram(tmp.path(), jpeg(640, 360)).await;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    // The refused write ends the attempt: no ffmpeg run, no partial file.
    assert_eq!(calls, 0);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(
        fs::read(tmp.path().join("chat1/video.mp4")).unwrap(),
        b"video"
    );
}

#[tokio::test]
async fn cancelled_thumbnail_fetch_leaves_no_partial_file() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/video.mp4");
    write(&source, b"video");
    let (started, fetching) = tokio::sync::oneshot::channel();
    let fetch = async {
        let _ = started.send(());
        pending::<Option<Vec<u8>>>().await
    };
    // Dropping the step mid-fetch, as a stopped backup does, writes nothing.
    tokio::select! {
        () = pregenerate(tmp.path(), None, &source, fetch) => panic!("the fetch never ends"),
        sent = fetching => sent.unwrap(),
    }
    assert!(!tmp.path().join(".thumbs").exists());
    assert_eq!(fs::read(&source).unwrap(), b"video");
}

#[tokio::test]
async fn thumbnail_cache_requires_a_folder_under_the_media_root() {
    for relative in ["media/video.mp4", "outside/video.mp4"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let source = tmp.path().join(relative);
        write(&source, b"video");
        let polled = Cell::new(false);
        let fetch = async {
            polled.set(true);
            Some(jpeg(320, 180))
        };
        pregenerate(&root, None, &source, fetch).await;
        assert!(!polled.get(), "{relative}");
        assert!(!root.join(".thumbs").exists(), "{relative}");
    }
}

#[tokio::test]
async fn a_cached_server_thumb_is_reused_without_downloading() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/video.mp4");
    write(&source, b"video");
    let cached = still(tmp.path(), "chat1/video.mp4");
    let original = render(&jpeg(320, 180)).unwrap();
    write(&cached, &original);
    let polled = Cell::new(false);
    let fetch = async {
        polled.set(true);
        Some(jpeg(640, 360))
    };
    pregenerate(tmp.path(), None, &source, fetch).await;
    assert!(!polled.get());
    assert_eq!(fs::read(&cached).unwrap(), original);
}

#[tokio::test]
async fn b_generates_the_local_320px_still() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/video.mp4");
    write(&source, b"video");
    let calls = Cell::new(0);
    let webp = render(&jpeg(640, 360)).ok();
    pregenerate_with(tmp.path(), None, &source, none(), frame(&calls, webp)).await;
    assert_eq!(calls.get(), 1);
    let (w, h) = size(&still(tmp.path(), "chat1/video.mp4"));
    assert!(w <= 320 && h <= 320);
}

#[tokio::test]
async fn b_does_not_run_ffmpeg_when_a_320px_still_is_already_cached() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/video.mp4");
    write(&source, b"video");
    write(&still(tmp.path(), "chat1/video.mp4"), b"existing");
    let calls = Cell::new(0);
    pregenerate_with(tmp.path(), None, &source, none(), frame(&calls, None)).await;
    assert_eq!(calls.get(), 0);
}

// Beyond 9.x: the configured cache, as the viewer resolves it.
#[tokio::test]
async fn a_configured_cache_gets_the_still_in_the_viewers_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    let source = root.join("chat1/photo.jpg");
    write(&source, &jpeg(300, 300));
    let configured = tmp.path().join("thumbs");
    pregenerate(&root, Some(&configured), &source, none()).await;
    let dir = ta_export::media::thumbnail_cache_dir(&root, Some(&configured));
    assert!(dir.join("320/chat1/photo.jpg.webp").exists());
    assert!(!root.join(".thumbs").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_folder_in_the_cache_is_not_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/photo.jpg");
    write(&source, &jpeg(300, 300));
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::create_dir_all(tmp.path().join(".thumbs/320")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, tmp.path().join(".thumbs/320/chat1")).unwrap();
    run(tmp.path(), &source).await;
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

// The backup names its files below the resolved media folder. On Windows
// that is `\\?\C:\...` with long names, while the setting may hold 8.3 ones.
#[tokio::test]
async fn a_source_below_the_resolved_root_gets_its_still() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().canonicalize().unwrap().join("chat1/photo.jpg");
    write(&source, &jpeg(300, 300));
    run(tmp.path(), &source).await;
    assert!(still(tmp.path(), "chat1/photo.jpg").exists());
}

// A media setting that names a linked folder spells the root another way
// than the stored file does.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_media_folder_still_gets_the_still() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    let source = real.join("chat1/photo.jpg");
    write(&source, &jpeg(300, 300));
    let root = tmp.path().join("media");
    std::os::unix::fs::symlink(&real, &root).unwrap();
    run(&root, &source.canonicalize().unwrap()).await;
    assert!(still(&real, "chat1/photo.jpg").exists());
}

// The backup and the listener decode under the viewer's limit: a video
// frame runs only while it holds one of the process's video decodes.
#[tokio::test]
async fn a_video_frame_holds_one_of_the_shared_video_decodes() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1/video.mp4");
    write(&source, b"video");
    let held = Cell::new(None);
    let frame = |_| {
        held.set(Some(crate::VIDEO_DECODES.available_permits()));
        ready(None)
    };
    pregenerate_with(tmp.path(), None, &source, none(), frame).await;
    assert!(held.get().is_some_and(|free| free < 2), "{:?}", held.get());
}

/// A cache that cannot be written: a file stands where its folder goes.
async fn unwritable(name: &str) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("chat1").join(name);
    write(&source, &jpeg(300, 300));
    write(&tmp.path().join(".thumbs/320"), b"");
    let log = ta_say::capture();
    let still = render(&jpeg(300, 300)).ok();
    pregenerate_with(tmp.path(), None, &source, none(), |_| ready(still)).await;
    log.take()
}

#[tokio::test]
async fn only_a_video_logs_that_its_still_was_not_written() {
    assert_eq!(
        unwritable("clip.mp4").await,
        [
            "WARNING - telegram_archive.web.thumbnails - Video thumbnail generation failed: the cache folder cannot be used"
        ]
    );
    assert!(unwritable("photo.jpg").await.is_empty());
}
