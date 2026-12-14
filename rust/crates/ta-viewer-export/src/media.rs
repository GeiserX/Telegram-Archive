use jiff::tz::TimeZone;
use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use ta_db::Database;
use ta_export::{
    Value, export_timezone,
    media::{MediaSource, cached_poster, media_source, names_file},
};
use tokio::{process::Command, runtime::Handle, time::timeout};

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

pub(super) struct Files<'a>(pub &'a Settings, pub &'a Database);

impl MediaSource for Files<'_> {
    fn resolve(&self, stored: &str, account_id: i64, chat_id: i64) -> Option<PathBuf> {
        media_source(stored, &self.0.root, chat_id, |relative| {
            self.owns(account_id, chat_id, relative)
        })
    }

    // Runs on the blocking writer thread, as `poster` does. A failed read
    // confirms nothing.
    fn owns(&self, account_id: i64, chat_id: i64, relative: &str) -> bool {
        let Some(name) = relative.rsplit('/').next().filter(|n| !n.is_empty()) else {
            return false;
        };
        let pattern = format!(
            "%{}",
            name.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        // The LIKE only narrows the chat's rows to this file name; each stored
        // form (relative, absolute, Windows) is then matched exactly.
        const SQL: &str = "SELECT file_path FROM media
            WHERE account_id=$1 AND chat_id=$2 AND file_path LIKE $3 ESCAPE '\\'
            UNION ALL SELECT file_path FROM media_versions
            WHERE account_id=$1 AND chat_id=$2 AND file_path LIKE $3 ESCAPE '\\'";
        let paths: sqlx::Result<Vec<String>> = Handle::current().block_on(async {
            match self.1 {
                Database::Sqlite(pool) => {
                    sqlx::query_scalar(SQL)
                        .bind(account_id)
                        .bind(chat_id)
                        .bind(&pattern)
                        .fetch_all(pool)
                        .await
                }
                Database::Postgres(pool) => {
                    sqlx::query_scalar(SQL)
                        .bind(account_id)
                        .bind(chat_id)
                        .bind(&pattern)
                        .fetch_all(pool)
                        .await
                }
            }
        });
        paths.is_ok_and(|paths| {
            paths
                .iter()
                .any(|stored| names_file(stored, &self.0.root, relative))
        })
    }

    fn poster(
        &mut self,
        media: &Value,
        source: &Path,
        may_generate: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        let root = self.0.root.canonicalize()?;
        let cache = self.0.cache.clone().or_else(|| {
            root.join(".thumbs")
                .canonicalize()
                .ok()
                .filter(|p| p.starts_with(&root))
        });
        if let Some(cache) = cache
            && let Some(bytes) = cached_poster(media, source, &self.0.root, &cache)
        {
            return Ok(Some(bytes));
        }
        if !may_generate {
            return Ok(None);
        }
        let Some(png) = Handle::current().block_on(still(source)) else {
            return Ok(None);
        };
        // Many FFmpeg builds can decode these videos but omit libwebp.
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .map_err(io::Error::other)?;
        let mut webp = io::Cursor::new(Vec::new());
        image
            .write_to(&mut webp, image::ImageFormat::WebP)
            .map_err(io::Error::other)?;
        Ok(Some(webp.into_inner()))
    }
}

// The viewer's thumbnail cache is read-only here. A cache miss may produce
// an in-memory still within ta-export's generation budget.
async fn still(source: &Path) -> Option<Vec<u8>> {
    for seek in ["1", "0"] {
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
                seek,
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
        if let Ok(Ok(result)) = timeout(Duration::from_secs(15), output).await
            && result.status.success()
            && !result.stdout.is_empty()
        {
            return Some(result.stdout);
        }
    }
    None
}
