use jiff::tz::TimeZone;
use std::{
    io,
    path::{Path, PathBuf},
};
use ta_db::Database;
use ta_export::{
    Value, export_timezone,
    media::{LEGACY_CLAIMS, LEGACY_ROWS, MediaSource, cached_poster, confirm_legacy, media_source},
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
        media_source(stored, &self.0.root, chat_id, |stored, fallback, file| {
            self.confirms(account_id, chat_id, stored, fallback, file)
        })
    }

    // Runs on the blocking writer thread, as `poster` does.
    fn confirms(
        &self,
        account_id: i64,
        chat_id: i64,
        stored: &str,
        fallback: &str,
        file: &Path,
    ) -> bool {
        confirm_legacy(
            &self.0.root,
            stored,
            fallback,
            file,
            |pattern| {
                blocking!(self.1, |pool| sqlx::query_as(LEGACY_ROWS)
                    .bind(account_id)
                    .bind(chat_id)
                    .bind(pattern)
                    .fetch_all(pool)
                    .await)
                .ok()
            },
            |[user, group, channel], pattern| {
                blocking!(self.1, |pool| sqlx::query_scalar(LEGACY_CLAIMS)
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
        let root = self.0.root.canonicalize()?;
        let allowed = self.0.cache.is_some()
            || root
                .join(".thumbs")
                .canonicalize()
                .ok()
                .is_some_and(|p| p.starts_with(&root));
        if allowed
            && let Some(bytes) = cached_poster(media, source, &self.0.root, self.0.cache.as_deref())
        {
            return Ok(Some(bytes));
        }
        if !may_generate {
            return Ok(None);
        }
        // On a cold export keep the poster in memory within the generation budget.
        Ok(Handle::current().block_on(ta_thumbnails::video(source)))
    }
}
