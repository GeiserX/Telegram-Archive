use crate::env::{Env, csv};
use crate::{ConfigError, Result};
use std::collections::BTreeSet;

#[derive(Clone)]
pub struct MediaConfig {
    pub download_media: bool,
    pub max_media_size_mb: i64,
    pub download_media_types: BTreeSet<String>,
    pub download_document_mime_types: BTreeSet<String>,
    pub download_document_mime_extensions: BTreeSet<String>,
    pub download_chat_description: bool,
    pub media_open_cmd: String,
    pub media_open_path_cmd: String,
    pub download_timeout_seconds: i64,
    pub refresh_max_attempts: i64,
    pub refresh_timeout: std::time::Duration,
    pub media_flood_sleep_threshold: i64,
    pub dialog_flood_sleep_threshold: i64,
    pub max_filename_bytes: i64,
    pub max_media_download_attempts: i64,
    pub parallel_download_enabled: bool,
    pub parallel_download_min_size_mb: i64,
    pub parallel_download_connections: i64,
    pub parallel_download_part_size_kb: i64,
    pub skip_media_delete_existing: bool,
    pub download_youtube_videos: bool,
    pub youtube_videos_delete_existing: bool,
}

fn normalize_mime(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

fn mime_part(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
}

impl MediaConfig {
    pub(crate) fn parse(env: &Env, warnings: &mut Vec<&'static str>) -> Result<Self> {
        let download_media = env.flag("DOWNLOAD_MEDIA", true)?;
        let max_media_size_mb = env.int("MAX_MEDIA_SIZE_MB", 100)?;
        let download_media_types: BTreeSet<_> = csv(env.raw("DOWNLOAD_MEDIA_TYPES"))
            .map(str::to_lowercase)
            .collect();
        if download_media_types.iter().any(|s| {
            !matches!(
                s.as_str(),
                "photo"
                    | "video"
                    | "video_note"
                    | "animation"
                    | "voice"
                    | "audio"
                    | "sticker"
                    | "document"
                    | "webpage"
            )
        }) {
            return Err(ConfigError::invalid(
                "DOWNLOAD_MEDIA_TYPES",
                "unknown media type",
            ));
        }
        let download_document_mime_types: BTreeSet<_> =
            csv(env.raw("DOWNLOAD_DOCUMENT_MIME_TYPES"))
                .map(normalize_mime)
                .collect();
        let mut extensions = BTreeSet::new();
        for mime in &download_document_mime_types {
            if !mime
                .split_once('/')
                .is_some_and(|(a, b)| mime_part(a) && mime_part(b))
            {
                return Err(ConfigError::invalid(
                    "DOWNLOAD_DOCUMENT_MIME_TYPES",
                    "expected full MIME type/subtype",
                ));
            }
            if let Some(exts) = mime_guess::get_mime_extensions_str(mime) {
                extensions.extend(exts.iter().map(|e| format!(".{}", e.to_lowercase())));
            } else {
                warnings
                    .push("DOWNLOAD_DOCUMENT_MIME_TYPES contains a type with no known extension");
            }
        }
        let kb = env
            .int("PARALLEL_DOWNLOAD_PART_SIZE_KB", 512)
            .unwrap_or(512)
            .clamp(4, 512);
        let mut refresh_limit = |key, default, warning| {
            env.int(key, default).unwrap_or_else(|_| {
                warnings.push(warning);
                default
            })
        };
        Ok(Self {
            download_media,
            max_media_size_mb,
            download_media_types,
            download_document_mime_types,
            download_document_mime_extensions: extensions,
            download_chat_description: env.flag("DOWNLOAD_CHAT_DESCRIPTION", false)?,
            media_open_cmd: env.trimmed("MEDIA_OPEN_CMD").into(),
            media_open_path_cmd: env.trimmed("MEDIA_OPEN_PATH_CMD").into(),
            download_timeout_seconds: env.int("DOWNLOAD_TIMEOUT_SECONDS", 3600)?,
            refresh_max_attempts: refresh_limit(
                "MEDIA_REFRESH_MAX_ATTEMPTS",
                3,
                "Invalid MEDIA_REFRESH_MAX_ATTEMPTS, using 3",
            ),
            refresh_timeout: std::time::Duration::from_secs(
                refresh_limit(
                    "MEDIA_REFRESH_TIMEOUT_SECONDS",
                    120,
                    "Invalid MEDIA_REFRESH_TIMEOUT_SECONDS, using 120",
                )
                .max(0) as u64,
            ),
            media_flood_sleep_threshold: env.int("MEDIA_FLOOD_SLEEP_THRESHOLD", 60)?,
            dialog_flood_sleep_threshold: env.int("DIALOG_FLOOD_SLEEP_THRESHOLD", 60)?,
            max_filename_bytes: env.int("MEDIA_MAX_FILENAME_BYTES", 143)?,
            max_media_download_attempts: env.int("MEDIA_MAX_DOWNLOAD_ATTEMPTS", 5)?,
            parallel_download_enabled: env.flag("PARALLEL_DOWNLOAD_ENABLED", false)?,
            parallel_download_min_size_mb: env.int("PARALLEL_DOWNLOAD_MIN_SIZE_MB", 20)?.max(1),
            parallel_download_connections: env.int("PARALLEL_DOWNLOAD_CONNECTIONS", 4)?.clamp(2, 8),
            parallel_download_part_size_kb: 1 << kb.ilog2(),
            skip_media_delete_existing: env.flag("SKIP_MEDIA_DELETE_EXISTING", false)?,
            download_youtube_videos: env.flag("DOWNLOAD_YOUTUBE_VIDEOS", false)?,
            youtube_videos_delete_existing: env.flag("YOUTUBE_VIDEOS_DELETE_EXISTING", false)?,
        })
    }

    pub fn get_max_media_size_bytes(&self) -> i64 {
        if self.max_media_size_mb <= 0 {
            i64::MAX
        } else {
            self.max_media_size_mb.saturating_mul(1 << 20)
        }
    }
    pub fn get_parallel_download_min_size_bytes(&self) -> i64 {
        self.parallel_download_min_size_mb.saturating_mul(1 << 20)
    }
    pub fn get_parallel_download_part_size_bytes(&self) -> i64 {
        self.parallel_download_part_size_kb * 1024
    }
    pub fn should_download_media_type(&self, kind: Option<&str>) -> bool {
        self.download_media_types.is_empty()
            || kind.is_some_and(|k| self.download_media_types.contains(k))
    }
    pub fn document_mime_allowed(&self, mime: Option<&str>, file_name: Option<&str>) -> bool {
        self.download_document_mime_types.is_empty()
            || mime.is_some_and(|m| {
                self.download_document_mime_types
                    .contains(&normalize_mime(m))
            })
            || file_name
                .and_then(|f| {
                    f.rsplit('/')
                        .next()?
                        .trim_start_matches('.')
                        .rsplit_once('.')
                })
                .map(|(_, extension)| extension)
                .is_some_and(|e| {
                    self.download_document_mime_extensions
                        .contains(&format!(".{}", e.to_lowercase()))
                })
    }
    pub fn should_delete_youtube_videos(&self) -> bool {
        self.youtube_videos_delete_existing && !self.download_youtube_videos
    }
}
