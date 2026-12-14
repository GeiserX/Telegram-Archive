use crate::render;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

pub async fn video(source: &Path) -> Option<Vec<u8>> {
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
        if let Ok(Ok(out)) = timeout(Duration::from_secs(15), output).await
            && out.status.success()
            && !out.stdout.is_empty()
        {
            return tokio::task::spawn_blocking(move || render(&out.stdout))
                .await
                .ok()?;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
