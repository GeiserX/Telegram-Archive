// SPDX-License-Identifier: GPL-3.0-or-later
use std::{
    io,
    path::{Path, PathBuf},
};
use ta_command::Context;
use ta_db::Database;
use ta_export::{
    Value,
    media::{
        ArchiveMedia, LEGACY_CLAIMS, LEGACY_ROWS, MediaSource, confirm_legacy, media_source_in,
    },
};
use tokio::runtime::Handle;

// Runs `$body` with the archive's pool, blocking this thread.
macro_rules! blocking {
    ($db:expr, |$pool:ident| $body:expr) => {
        Handle::current().block_on(async {
            match $db {
                Database::Sqlite($pool) => $body,
                Database::Postgres($pool) => $body,
            }
        })
    };
}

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
            |stored, fallback, file| self.confirms(account_id, chat_id, stored, fallback, file),
        )
    }

    // Runs on the export's blocking worker, with the viewer's rule.
    fn confirms(
        &self,
        account_id: i64,
        chat_id: i64,
        stored: &str,
        fallback: &str,
        file: &Path,
    ) -> bool {
        let Some(db) = &self.db else {
            return false;
        };
        confirm_legacy(
            &self.root,
            stored,
            fallback,
            file,
            |pattern| {
                blocking!(db, |pool| sqlx::query_as(LEGACY_ROWS)
                    .bind(account_id)
                    .bind(chat_id)
                    .bind(pattern)
                    .fetch_all(pool)
                    .await)
                .ok()
            },
            |[user, group, channel], pattern| {
                blocking!(db, |pool| sqlx::query_scalar(LEGACY_CLAIMS)
                    .bind(account_id)
                    .bind(chat_id)
                    .bind(user)
                    .bind(group)
                    .bind(channel)
                    .bind(pattern)
                    .fetch_all(pool)
                    .await)
                .ok()
            },
        )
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
        // Every name is 20 bytes long and is also the file's content.
        let names = [
            "111111111111_doc.bin",
            "222222222222_doc.bin",
            "333333333333_doc.bin",
            "444444444444_doc.bin",
            "555555555555_doc.bin",
        ];
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("media");
        fs::create_dir_all(root.join("3")).unwrap();
        for name in names {
            fs::write(root.join("3").join(name), name).unwrap();
        }
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        // Migration 013 moved the rows of group -3 to `-3/` and left the files
        // in `3/`, the folder of user chat 3 too. `2` is named only by group -3
        // of account 2 (and by user chat 3), `4` by the group and by user chat
        // 3, and `5` records another size.
        sqlx::raw_sql(
            "INSERT INTO accounts(id,label) VALUES(2,'second');
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
             (1,-3,'group','group',0),(1,3,'user','private',0),(2,-3,'other','group',0);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
             (1,-3,1,'2025-01-01',0,0),(1,3,1,'2025-01-01',0,0),(2,-3,1,'2025-01-01',0,0);
            INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,file_size,downloaded) VALUES
             (1,-3,1,'own','document','-3/111111111111_doc.bin',20,1),
             (1,3,1,'user','document','3/222222222222_doc.bin',20,1),
             (2,-3,1,'other','document','-3/222222222222_doc.bin',20,1),
             (1,-3,1,'same','document','-3/444444444444_doc.bin',20,1),
             (1,3,1,'user_same','document','3/444444444444_doc.bin',20,1),
             (1,-3,1,'size','document','-3/555555555555_doc.bin',21,1);
            INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,downloaded,file_path,file_size)
             VALUES (1,-3,1,'own','2025-01-01','2025-01-01',1,'-3/333333333333_doc.bin',20);",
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
            let stored = names.map(|name| format!("-3/{name}"));
            let detached: Vec<_> = stored.iter().map(|n| files.resolve(n, 1, -3)).collect();
            files.attach(db);
            let attached: Vec<_> = stored.iter().map(|n| files.resolve(n, 1, -3)).collect();
            (detached, attached, root.canonicalize().unwrap())
        })
        .await
        .unwrap();
        let (detached, attached, root) = resolved;
        assert_eq!(detached, [None, None, None, None, None]);
        assert_eq!(
            attached,
            [
                Some(root.join("3/111111111111_doc.bin")),
                None,
                Some(root.join("3/333333333333_doc.bin")),
                None,
                None
            ]
        );
    }
}
