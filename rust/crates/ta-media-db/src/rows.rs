use crate::{Error, Result, wait};
use std::{cell::RefCell, path::PathBuf};
use ta_db::Database;
use ta_media::{
    MediaKey, MediaRow, StorageAction, WriteOutcome,
    integrity::{BATCH_SIZE, TWIN_LIMIT},
};

pub(crate) struct Record {
    pub row: MediaRow,
    pub message_id: Option<i64>,
}

// Explicit projections work with both the integer account keys of Postgres
// and SQLite's wider integers. Some legacy rows have no chat or type.
macro_rules! projection {
    ($where:expr) => {
        concat!("SELECT CAST(account_id AS BIGINT), id, chat_id, type, file_name, file_path,
                        file_size, content_hash, downloaded, skip_reason, width, height, message_id
                 FROM media WHERE ", $where)
    };
}

type Fields = (
    i64,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    i32,
    Option<String>,
    Option<i32>,
    Option<i32>,
    Option<i64>,
);

impl From<Fields> for Record {
    fn from(fields: Fields) -> Self {
        let (
            account_id,
            id,
            chat_id,
            kind,
            file_name,
            path,
            size,
            content_hash,
            downloaded,
            skip_reason,
            width,
            height,
            message_id,
        ) = fields;
        Self {
            message_id,
            row: MediaRow {
                key: MediaKey { account_id, id },
                chat_id: chat_id.unwrap_or_default(),
                kind: kind.unwrap_or_default(),
                file_name,
                file_path: path.map(PathBuf::from),
                file_size: size.and_then(|v| v.try_into().ok()),
                content_hash,
                downloaded: downloaded == 1,
                skip_reason,
                width: width.map(|v| v.max(0) as u32),
                height: height.map(|v| v.max(0) as u32),
            },
        }
    }
}

pub(crate) async fn find_hash(db: &Database, account: i64, hash: &str) -> Result<Option<MediaRow>> {
    if hash.is_empty() {
        return Ok(None);
    }
    let row = with_pool!(
        db,
        pool,
        sqlx::query_as::<_, Fields>(projection!(
            "account_id = $1 AND content_hash = $2 AND downloaded = 1 ORDER BY id LIMIT 1"
        ))
        .bind(account)
        .bind(hash)
        .fetch_optional(pool)
        .await?
    );
    Ok(row.map(|r| Record::from(r).row))
}

pub(crate) async fn current(db: &Database, key: &MediaKey) -> Result<Option<MediaRow>> {
    let fields = with_pool!(
        db,
        pool,
        sqlx::query_as::<_, Fields>(projection!("account_id = $1 AND id = $2"))
            .bind(key.account_id)
            .bind(&key.id)
            .fetch_optional(pool)
            .await?
    );
    Ok(fields.map(|r| Record::from(r).row))
}

async fn page(
    db: &Database,
    account: Option<i64>,
    chat: Option<i64>,
    after: Option<&MediaKey>,
) -> Result<Vec<Fields>> {
    // A nullable cursor in an OR clause can force a fresh scan from the
    // beginning on every page. Keep the range predicate indexable.
    macro_rules! query {
        ($range:literal $(, $arg:expr)*) => {
            with_pool!(db, pool, sqlx::query_as::<_, Fields>(projection!(concat!(
                "(downloaded = 1 OR file_path IS NOT NULL)
                 AND ($1 IS NULL OR account_id = $1)
                 AND ($2 IS NULL OR chat_id = $2) ", $range,
                " ORDER BY media.account_id, id LIMIT $3"
            )))
            .bind(account).bind(chat).bind(BATCH_SIZE as i64)$(.bind($arg))*
            .fetch_all(pool).await?)
        };
    }
    Ok(match after {
        Some(key) => query!("AND (account_id, id) > ($4, $5)", key.account_id, &key.id),
        None => query!(""),
    })
}

/// Fetch and release a whole page before any callbacks. Holding a cursor
/// through a repair would deadlock a single-connection SQLite pool.
pub(crate) fn scan(
    db: &Database,
    account: Option<i64>,
    chat: Option<i64>,
) -> impl Iterator<Item = Result<Record>> + '_ {
    let mut batch = Vec::new().into_iter();
    let mut last = None;
    let mut done = false;
    std::iter::from_fn(move || {
        if batch.len() == 0 && !done {
            match wait(page(db, account, chat, last.as_ref())) {
                Ok(rows) => {
                    done = rows.len() < BATCH_SIZE;
                    last = rows.last().map(|r| MediaKey {
                        account_id: r.0,
                        id: r.1.clone(),
                    });
                    batch = rows.into_iter();
                }
                Err(e) => {
                    done = true;
                    return Some(Err(e));
                }
            }
        }
        batch.next().map(|r| Ok(Record::from(r)))
    })
}

/// Recovery may use saved versions and other accounts. A failed optional
/// lookup leaves only the filesystem candidates, as in the Python check.
pub(crate) fn twins(db: &Database, hash: &str) -> Vec<PathBuf> {
    let paths = wait(async {
        with_pool!(
            db,
            pool,
            sqlx::query_scalar::<_, String>(
                "SELECT file_path FROM (
                SELECT file_path, 0 AS priority FROM media WHERE content_hash = $1
                UNION ALL
                SELECT file_path, 1 FROM media_versions WHERE content_hash = $1
             ) AS copies WHERE file_path IS NOT NULL
             GROUP BY file_path ORDER BY MIN(priority), file_path LIMIT $2"
            )
            .bind(hash)
            .bind(TWIN_LIMIT as i64)
            .fetch_all(pool)
            .await
        )
    });
    paths
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

/// The media callbacks supply only a key. Retain the path and digest of
/// the row just yielded so a concurrent replacement cannot be marked lost.
pub(crate) struct Pass<'a> {
    db: &'a Database,
    current: RefCell<Option<MediaRow>>,
}

impl<'a> Pass<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self {
            db,
            current: RefCell::new(None),
        }
    }

    pub fn rows(&self, chat: Option<i64>, writing: bool) -> impl Iterator<Item = Result<MediaRow>> {
        scan(self.db, None, chat).map(move |record| {
            let row = record?.row;
            if writing {
                self.current.replace(Some(row.clone()));
            }
            Ok(row)
        })
    }

    pub fn apply(&self, key: &MediaKey, action: StorageAction) -> WriteOutcome {
        let current = self.current.borrow();
        let Some(row) = current.as_ref().filter(|row| row.key == *key) else {
            return WriteOutcome::Failed;
        };
        wait(apply(self.db, row, action)).unwrap_or(WriteOutcome::Failed)
    }
}

// Each single-statement write commits independently, so a failed repair
// cannot roll back earlier rows or poison subsequent Postgres statements.
pub(crate) async fn apply(
    db: &Database,
    row: &MediaRow,
    action: StorageAction,
) -> Result<WriteOutcome> {
    let path = row.file_path.as_deref().and_then(|p| p.to_str());
    macro_rules! update {
        ($sql:literal $(, $arg:expr)*) => {
            with_pool!(db, pool, sqlx::query(concat!($sql,
                " AND account_id = $1 AND id = $2 AND file_path IS NOT DISTINCT FROM $3
                  AND content_hash IS NOT DISTINCT FROM $4"))
                .bind(row.key.account_id).bind(&row.key.id).bind(path).bind(&row.content_hash)
                $(.bind($arg))*.execute(pool).await?.rows_affected())
        };
    }
    let changed = match action {
        StorageAction::MarkDownloaded => {
            update!("UPDATE media SET downloaded = 1 WHERE downloaded = 0")
        }
        // The state is part of the CAS. A scan only refetches downloaded
        // rows; the single-row repair also requeues a pending row at the
        // retry cap, as Python's mark_media_for_redownload(keep_path=True).
        StorageAction::RefetchKeepingPath => update!(
            "UPDATE media SET downloaded = 0, download_date = NULL, download_attempts = 0
             WHERE downloaded = $5",
            i32::from(row.downloaded)
        ),
        StorageAction::FillDimensions { width, height } => update!(
            "UPDATE media SET width = $5, height = $6
             WHERE type = 'photo' AND width IS NULL AND height IS NULL",
            i32::try_from(width).map_err(|_| Error::Storage)?,
            i32::try_from(height).map_err(|_| Error::Storage)?
        ),
        StorageAction::Repoint(path) => {
            let new = path.to_str().ok_or(Error::Storage)?;
            if update!("UPDATE media SET file_path = $5 WHERE TRUE", new) == 0 {
                // The file already moved. Only a row that names the new path
                // completes the repair; else the pass defers, as Python's
                // repair_media_extensions does for a failed repoint.
                let now = current(db, &row.key).await?;
                return Ok(match now.and_then(|r| r.file_path) {
                    Some(stored) if stored == path => WriteOutcome::Changed,
                    _ => WriteOutcome::Failed,
                });
            }
            1
        }
    };
    Ok(if changed == 0 {
        WriteOutcome::Unchanged
    } else {
        WriteOutcome::Changed
    })
}

/// Names under which this account may have a shared copy of these bytes.
pub(crate) fn names(db: &Database, account: i64, hash: &str) -> Vec<String> {
    wait(async {
        with_pool!(
            db,
            pool,
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT file_name FROM media WHERE account_id = $1
                 AND content_hash = $2 AND downloaded = 1 AND file_name IS NOT NULL
                 ORDER BY file_name LIMIT $3"
            )
            .bind(account)
            .bind(hash)
            .bind(TWIN_LIMIT as i64)
            .fetch_all(pool)
            .await
        )
    })
    .unwrap_or_default()
}
