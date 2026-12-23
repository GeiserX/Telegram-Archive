use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fmt, io,
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tempfile::TempPath;
use tokio::{fs::File, io::AsyncReadExt, process::Command, sync::Semaphore, time::timeout};

static TOOL_SLOTS: Semaphore = Semaphore::const_new(2);
static NO_PROBE: AtomicBool = AtomicBool::new(false);
static NO_EXTRACT: AtomicBool = AtomicBool::new(false);

/// One warning per process and tool, then debug lines. Never the path.
fn warn_once(warned: &AtomicBool, text: fmt::Arguments<'_>) {
    if warned.swap(true, Ordering::Relaxed) {
        ta_say::say!(Debug, "transcription", "Transcription: {text}");
    } else {
        ta_say::say!(Warn, "transcription", "Transcription: {text}");
    }
}

/// Why a tool gave no answer, in the words of 9.x.
fn failure(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound => "not installed",
        io::ErrorKind::PermissionDenied => "PermissionError",
        io::ErrorKind::TimedOut => "TimeoutExpired",
        _ => "failed",
    }
}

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
    Ok(hex::encode(hash.finalize()))
}

#[derive(Debug, Clone, Copy)]
pub struct AudioProbe {
    pub has_audio: bool,
    pub duration: Option<f64>,
}

pub async fn probe_audio(path: &Path) -> Option<AudioProbe> {
    let probe = run_probe(path).await;
    let reason = match &probe {
        Ok(Some(_)) => "",
        Ok(None) => "failed",
        Err(e) => failure(e),
    };
    if !reason.is_empty() {
        warn_once(
            &NO_PROBE,
            format_args!("ffprobe {reason}; sending the file without the audio check"),
        );
    }
    probe.ok().flatten()
}

async fn run_probe(path: &Path) -> io::Result<Option<AudioProbe>> {
    let _permit = TOOL_SLOTS.acquire().await.expect("never closed");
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
    .await??;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(read_probe(&output.stdout))
}

fn read_probe(json: &[u8]) -> Option<AudioProbe> {
    let data: Value = serde_json::from_slice(json).ok()?;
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
    let track = run_extract(path).await;
    let reason = match &track {
        Ok(Some(_)) => "",
        Ok(None) => "failed",
        Err(e) => failure(e),
    };
    if !reason.is_empty() {
        warn_once(
            &NO_EXTRACT,
            format_args!("ffmpeg {reason}; sending the stored file instead of its audio track"),
        );
    }
    track.ok().flatten()
}

async fn run_extract(path: &Path) -> io::Result<Option<TempPath>> {
    let _permit = TOOL_SLOTS.acquire().await.expect("never closed");
    let dest = tempfile::Builder::new()
        .prefix("transcription-")
        .suffix(".ogg")
        .tempfile()?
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
    .await??;
    let written = status.success() && tokio::fs::metadata(&dest).await?.len() > 0;
    Ok(written.then_some(dest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without ffprobe or ffmpeg every file of a drain would say so.
    #[test]
    fn a_missing_tool_is_one_warning_and_then_a_debug_line() {
        let warned = AtomicBool::new(false);
        let missing = failure(&io::ErrorKind::NotFound.into());
        let log = ta_say::capture();
        for _ in 0..3 {
            warn_once(&warned, format_args!("ffprobe {missing}; sending the file"));
        }
        let text = "Transcription: ffprobe not installed; sending the file";
        assert_eq!(
            log.take(),
            [
                format!("WARNING - telegram_archive.transcription - {text}"),
                format!("DEBUG - telegram_archive.transcription - {text}"),
                format!("DEBUG - telegram_archive.transcription - {text}")
            ]
        );
    }

    /// A file ffprobe cannot read, or no ffprobe at all: a line without the
    /// path of the file.
    #[tokio::test]
    async fn a_failed_audio_check_is_logged_without_the_path() {
        let file = tempfile::Builder::new()
            .prefix("private-name")
            .tempfile()
            .unwrap();
        let log = ta_say::capture();
        assert!(probe_audio(file.path()).await.is_none());
        assert!(extract_audio(file.path()).await.is_none());
        let said = log.take();
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("sending the file without the audio check"));
        assert!(said[1].contains("sending the stored file instead of its audio track"));
        assert!(!said.iter().any(|l| l.contains("private-name")), "{said:?}");
    }
}
