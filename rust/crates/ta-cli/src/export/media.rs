// SPDX-License-Identifier: GPL-3.0-or-later
use std::{
    io,
    path::{Path, PathBuf},
};
use ta_command::Context;
use ta_db::Database;
use ta_export::{
    Value,
    media::{ArchiveMedia, MediaSource, media_source_in, names_file},
};
use tokio::runtime::Handle;

type Generate = fn(&Path) -> Option<Vec<u8>>;

/// One export's media, with the viewer's poster cache and still settings.
/// The root is canonicalized once, here. The archive rows decide whether a
/// missing file may come from the shared old chat folder, as in the viewer.
pub(super) struct Files {
    media: ArchiveMedia<Generate>,
    root: PathBuf,
    canonical: Option<PathBuf>,
    db: Option<Database>,
}

impl Files {
    pub fn new(ctx: &Context<'_>) -> Self {
        let cache = ctx
            .env
            .get("THUMBNAIL_CACHE_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let root = ctx.config.media_path.clone();
        Self {
            media: ArchiveMedia::new(&root, cache.as_deref(), video as Generate),
            canonical: root.canonicalize().ok(),
            root,
            db: None,
        }
    }

    /// The archive the export reads, to confirm which files a chat names.
    pub fn attach(&mut self, db: Database) {
        self.db = Some(db);
    }
}

// The viewer's still: the same FFmpeg arguments and WebP encoder, so the
// bytes match what the viewer serves and caches. Runs on the export's
// blocking worker, within ta-export's poster budget.
fn video(source: &Path) -> Option<Vec<u8>> {
    Handle::current().block_on(ta_thumbnails::video(source))
}

impl MediaSource for Files {
    fn resolve(&self, stored: &str, account_id: i64, chat_id: i64) -> Option<PathBuf> {
        media_source_in(
            stored,
            self.canonical.as_deref()?,
            &self.root,
            chat_id,
            |relative| self.owns(account_id, chat_id, relative),
        )
    }

    // Runs on the export's blocking worker. A failed read confirms nothing.
    fn owns(&self, account_id: i64, chat_id: i64, relative: &str) -> bool {
        let Some(db) = &self.db else {
            return false;
        };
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
            match db {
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
                .any(|stored| names_file(stored, &self.root, relative))
        })
    }

    fn poster(
        &mut self,
        media: &Value,
        source: &Path,
        may_generate: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        self.media.poster(media, source, may_generate)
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
            let mut files = Files {
                media: ArchiveMedia::new(&root, None, video as Generate),
                canonical: root.canonicalize().ok(),
                root: root.clone(),
                db: None,
            };
            files.poster(&media, &clip, true).unwrap().unwrap()
        })
        .await
        .unwrap();
        assert_eq!((&poster[..4], &poster[8..12]), (&b"RIFF"[..], &b"WEBP"[..]));
        assert_eq!(fs::read(cached).unwrap(), poster);
    }
}
