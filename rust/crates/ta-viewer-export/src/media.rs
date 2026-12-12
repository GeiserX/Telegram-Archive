use jiff::tz::TimeZone;
use std::{
    io,
    path::{Path, PathBuf},
};
use ta_export::{
    Value, export_timezone,
    media::{ArchiveMedia, MediaSource},
};
use tokio::runtime::Handle;

pub(super) struct Settings {
    pub root: PathBuf,
    pub cache: Option<PathBuf>,
    pub timezone: TimeZone,
}

impl Settings {
    pub fn from_env() -> Self {
        Self {
            root: PathBuf::from(
                ta_config::environment::var_os("BACKUP_PATH")
                    .unwrap_or_else(|| "/data/backups".into()),
            )
            .join("media"),
            cache: ta_config::environment::var("THUMBNAIL_CACHE_DIR")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            timezone: export_timezone(Some(
                &ta_config::environment::var("VIEWER_TIMEZONE")
                    .unwrap_or_else(|_| "Europe/Madrid".into()),
            )),
        }
    }
}

type Generate = fn(&Path) -> Option<Vec<u8>>;

/// One export's media. The root is canonicalized once, here.
pub(super) struct Files(ArchiveMedia<Generate>);

impl Files {
    pub fn new(settings: &Settings) -> Self {
        Self(ArchiveMedia::new(
            &settings.root,
            settings.cache.as_deref(),
            video as Generate,
        ))
    }
}

// Runs on the export's blocking worker, within ta-export's poster budget.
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
    use serde_json::json;
    use std::fs;

    #[test]
    fn configured_cache_outside_root_serves_posters() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("media");
        let cache = base.path().join("thumbs");
        fs::create_dir_all(root.join("-7")).unwrap();
        fs::create_dir_all(cache.join("320/-7")).unwrap();
        fs::write(root.join("-7/clip.mp4"), b"video").unwrap();
        fs::write(cache.join("320/-7/clip.mp4.webp"), b"cached").unwrap();
        let settings = Settings {
            root,
            cache: Some(cache),
            timezone: TimeZone::UTC,
        };
        let mut files = Files::new(&settings);
        let source = files.resolve("-7/clip.mp4").unwrap();
        let poster = files.poster(&json!({"file_path":"-7/clip.mp4"}), &source, false);
        assert_eq!(poster.unwrap().unwrap(), b"cached");
    }
}
