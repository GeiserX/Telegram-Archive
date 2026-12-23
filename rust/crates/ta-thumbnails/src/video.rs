use crate::{Failure, render};
use std::{io::ErrorKind, path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

/// The still of a video. A failure is logged as in 9.x.
pub async fn video(source: &Path) -> Option<Vec<u8>> {
    frame(source).await.inspect_err(Failure::log_video).ok()
}

/// [`video`] for a caller that logs the failure itself.
pub async fn frame(source: &Path) -> Result<Vec<u8>, Failure> {
    frame_with(Path::new("ffmpeg"), Duration::from_secs(15), source).await
}

async fn frame_with(ffmpeg: &Path, limit: Duration, source: &Path) -> Result<Vec<u8>, Failure> {
    let mut failure = Failure::Quiet;
    for time in ["1", "0"] {
        let output = Command::new(ffmpeg)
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
                // Undo the sample aspect ratio first, so an anamorphic frame
                // (720x576 at 64:45 shows as 16:9) is fitted at its display
                // shape. Square-pixel sources (sar 1, or unset) are unchanged.
                "scale=trunc(iw*sar):ih,setsar=1,scale=320:320:force_original_aspect_ratio=decrease",
                "-f",
                "image2pipe",
                "-vcodec",
                "mjpeg",
                "pipe:1",
            ])
            .output();
        match timeout(limit, output).await {
            Ok(Ok(out)) if out.status.success() && !out.stdout.is_empty() => {
                return tokio::task::spawn_blocking(move || render(&out.stdout))
                    .await
                    .unwrap_or_else(|_| Err(Failure::Other("the decoder stopped".into())));
            }
            // ffmpeg found no frame: 9.x says nothing.
            Ok(Ok(_)) => {}
            // No ffmpeg that this process can run.
            Ok(Err(e)) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
            }
            Ok(Err(e)) => failure = e.into(),
            Err(_) => {
                failure = Failure::Other(format!("ffmpeg took longer than {}s", limit.as_secs()));
            }
        }
    }
    Err(failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(60);

    /// The lines of two videos in a row, each with its own failure.
    async fn lines(ffmpeg: &str, limit: Duration) -> Vec<String> {
        let log = ta_say::capture();
        for name in ["one.mp4", "two.mp4"] {
            let failure = frame_with(Path::new(ffmpeg), limit, Path::new(name))
                .await
                .unwrap_err();
            failure.log_video();
        }
        log.take()
    }

    #[tokio::test]
    async fn without_ffmpeg_no_video_logs_a_line() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("ffmpeg");
        assert!(lines(missing.to_str().unwrap(), LIMIT).await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_video_without_a_frame_logs_no_line() {
        // Found on PATH: `false` is not in /bin on macOS.
        assert!(lines("false", LIMIT).await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_frame_is_logged_for_each_video() {
        // `echo` ends well and prints text where ffmpeg prints a picture.
        let line = "WARNING - telegram_archive.web.thumbnails - Video thumbnail generation failed: the image format is not supported";
        assert_eq!(lines("echo", LIMIT).await, [line, line]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_ffmpeg_is_logged_once_for_each_video() {
        let slow = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/slow.sh");
        let line = "WARNING - telegram_archive.web.thumbnails - Video thumbnail generation failed: ffmpeg took longer than 0s";
        assert_eq!(lines(slow, Duration::from_millis(1)).await, [line, line]);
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
        let frame = video(&source).await.unwrap();
        assert_eq!(&frame[12..16], b"VP8 ");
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
        let frame = video(&source).await.unwrap();
        let img = image::load_from_memory(&frame).unwrap();
        // 720x576 at 64:45 displays as 1024x576 (16:9), so it fits as 320x180.
        assert_eq!((img.width(), img.height()), (320, 180));
    }
}
