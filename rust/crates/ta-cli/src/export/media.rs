// SPDX-License-Identifier: GPL-3.0-or-later
use std::{
    io,
    path::{Path, PathBuf},
};
use ta_command::Context;
use ta_export::{
    Value,
    media::{ArchiveMedia, MediaSource},
};
use tokio::runtime::Handle;

type Generate = fn(&Path) -> Option<Vec<u8>>;

/// One export's media, with the viewer's poster cache and still settings.
/// The root is canonicalized once, here.
pub(super) struct Files(ArchiveMedia<Generate>);

impl Files {
    pub fn new(ctx: &Context<'_>) -> Self {
        let cache = ctx
            .env
            .get("THUMBNAIL_CACHE_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self(ArchiveMedia::new(
            &ctx.config.media_path,
            cache.as_deref(),
            video as Generate,
        ))
    }
}

// The viewer's still: the same FFmpeg arguments and WebP encoder, so the
// bytes match what the viewer serves and caches. Runs on the export's
// blocking worker, within ta-export's poster budget.
fn video(source: &Path) -> Option<Vec<u8>> {
    Handle::current().block_on(ta_thumbnails::video(source))
}

impl MediaSource for Files {
    fn resolve(&self, stored: &str) -> Option<PathBuf> {
        self.0.resolve(stored)
    }

    fn poster(
        &mut self,
        media: &Value,
        source: &Path,
        may_generate: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        self.0.poster(media, source, may_generate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    #[ignore = "requires local ffmpeg binary"]
    async fn cold_poster_is_viewer_webp_and_cached() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("media");
        fs::create_dir_all(root.join("-7")).unwrap();
        let clip = root.join("-7/fixture.mp4");
        let status = tokio::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .args(["color=c=green:s=64x64:d=2", "-c:v", "mpeg4"])
            .arg(&clip)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let cached = root.join(".thumbs/320/-7/fixture.mp4.webp");
        let poster = tokio::task::spawn_blocking(move || {
            let media = serde_json::json!({"file_path":"-7/fixture.mp4"});
            let mut files = Files(ArchiveMedia::new(&root, None, video as Generate));
            files.poster(&media, &clip, true).unwrap().unwrap()
        })
        .await
        .unwrap();
        assert_eq!((&poster[..4], &poster[8..12]), (&b"RIFF"[..], &b"WEBP"[..]));
        assert_eq!(fs::read(cached).unwrap(), poster);
    }
}
