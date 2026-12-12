use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{path::Path, process::Stdio, time::Duration};
use tempfile::TempPath;
use tokio::{fs::File, io::AsyncReadExt, process::Command, sync::Semaphore, time::timeout};

static TOOL_SLOTS: Semaphore = Semaphore::const_new(2);

pub async fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path).await?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[derive(Debug, Clone, Copy)]
pub struct AudioProbe {
    pub has_audio: bool,
    pub duration: Option<f64>,
}

pub async fn probe_audio(path: &Path) -> Option<AudioProbe> {
    let _permit = TOOL_SLOTS.acquire().await.ok()?;
    let output = timeout(
        Duration::from_secs(30),
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type:format=duration",
                "-of",
                "json",
                "-i",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let data: Value = serde_json::from_slice(&output.stdout).ok()?;
    let duration = &data["format"]["duration"];
    let duration = duration
        .as_f64()
        .or_else(|| duration.as_str()?.parse().ok())
        .filter(|n| n.is_finite() && *n > 0.);
    Some(AudioProbe {
        has_audio: data["streams"]
            .as_array()?
            .iter()
            .any(|s| s["codec_type"] == "audio"),
        duration,
    })
}

/// TempPath removes the output on failure, cancellation or completion.
pub async fn extract_audio(path: &Path) -> Option<TempPath> {
    let _permit = TOOL_SLOTS.acquire().await.ok()?;
    let dest = tempfile::Builder::new()
        .prefix("transcription-")
        .suffix(".ogg")
        .tempfile()
        .ok()?
        .into_temp_path();
    let status = timeout(
        Duration::from_secs(900),
        Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y", "-i"])
            .arg(path)
            .args([
                "-vn",
                "-sn",
                "-dn",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-c:a",
                "libopus",
                "-fflags",
                "+bitexact",
                "-flags:a",
                "+bitexact",
                "-f",
                "ogg",
            ])
            .arg(&dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .ok()?
    .ok()?;
    (status.success() && tokio::fs::metadata(&dest).await.ok()?.len() > 0).then_some(dest)
}
