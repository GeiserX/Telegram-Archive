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

    // F003: a missing file of chat -3 comes from the shared old folder `3`
    // only when a row of chat -3 in the same account names it in the chat's
    // current folder `-3/`, as migration 013 left it.
    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_fallback_needs_a_row_of_the_exported_chat() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("media");
        fs::create_dir_all(root.join("3")).unwrap();
        for name in ["1_doc.bin", "2_doc.bin", "3_doc.bin"] {
            fs::write(root.join("3").join(name), name).unwrap();
        }
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "INSERT INTO accounts(id,label) VALUES(2,'second');
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
             (1,-3,'group','group',0),(1,3,'user','private',0),(2,-3,'other','group',0);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
             (1,-3,1,'2025-01-01',0,0),(1,3,1,'2025-01-01',0,0),(2,-3,1,'2025-01-01',0,0);
            INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,downloaded) VALUES
             (1,-3,1,'own','document','-3/1_doc.bin',1),
             (1,3,1,'user','document','3/2_doc.bin',1),
             (2,-3,1,'other','document','-3/2_doc.bin',1);
            INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,downloaded,file_path)
             VALUES (1,-3,1,'own','2025-01-01','2025-01-01',1,'-3/3_doc.bin');",
        )
        .execute(pool)
        .await
        .unwrap();
        let resolved = tokio::task::spawn_blocking(move || {
            let mut files = Files {
                media: ArchiveMedia::new(&root, None, video as Generate),
                canonical: root.canonicalize().ok(),
                root: root.clone(),
                db: None,
            };
            let names = ["-3/1_doc.bin", "-3/2_doc.bin", "-3/3_doc.bin"];
            let detached: Vec<_> = names.iter().map(|n| files.resolve(n, 1, -3)).collect();
            files.attach(db);
            let attached: Vec<_> = names.iter().map(|n| files.resolve(n, 1, -3)).collect();
            (detached, attached, root.canonicalize().unwrap())
        })
        .await
        .unwrap();
        let (detached, attached, root) = resolved;
        assert_eq!(detached, [None, None, None]);
        assert_eq!(
            attached,
            [
                Some(root.join("3/1_doc.bin")),
                None,
                Some(root.join("3/3_doc.bin"))
            ]
        );
    }
}
