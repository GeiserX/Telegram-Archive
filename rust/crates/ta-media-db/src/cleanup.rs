//! Destructive passes are opt-in. Only committed deletions supply file
//! candidates. Scan remaining references across accounts before unlinking.
use crate::{Error, Result, wait, worker};
use futures_util::TryStreamExt;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};
use ta_db::Database;
use ta_media::{
    atomic::compute_file_hash,
    integrity::visible_media_root,
    layout::{SHARED, find_shared_blob, resolve_stored_media_path, shared_link_target},
};
use url::Url;

#[derive(Default)]
pub struct CleanupPolicy {
    pub skip_media_chat_ids: ta_config::ExactMediaSkips,
    pub skip_media_delete_existing: bool,
    pub download_youtube_videos: bool,
    pub youtube_videos_delete_existing: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct CleanupReport {
    pub deleted_records: usize,
    pub deleted_versions: usize,
    pub deleted_files: usize,
    pub deleted_symlinks: usize,
    pub deleted_blobs: usize,
    pub freed_bytes: u64,
    pub kept: usize,
    pub failed: usize,
}

// Only paths, names and hashes returned by DELETE can become candidates.
type Candidate = (Option<String>, Option<String>, Option<String>);
const DELETE_CHAT: &str = "DELETE FROM media WHERE account_id = $1 AND chat_id = $2
                         RETURNING file_path, file_name, content_hash";

fn names_file((path, name, hash): &Candidate) -> bool {
    path.is_some() || (name.is_some() && hash.is_some())
}

async fn root_visible(root: &Path) -> Result<bool> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || visible_media_root(&root).is_some())
        .await
        .map_err(|_| Error::Worker)
}

// Rows that name a file are the only record of it. Under a hidden or
// unmounted root those files cannot be found, so deleting the rows would
// orphan them for good. Keep the rows for a later run instead.
fn hidden_root() -> CleanupReport {
    CleanupReport {
        failed: 1,
        ..Default::default()
    }
}

pub async fn cleanup_skipped_chat(
    db: &Database,
    root: &Path,
    account: i64,
    chat: i64,
    policy: &CleanupPolicy,
) -> Result<CleanupReport> {
    if !policy.skip_media_delete_existing || !policy.skip_media_chat_ids.contains(chat) {
        return Ok(CleanupReport::default());
    }
    let visible = root_visible(root).await?;
    let (mut rows, versions) = with_pool!(db, pool, {
        let mut tx = pool.begin().await?;
        // Keep the selection and deletion on the same snapshot. SQLite
        // already does this, Postgres defaults to one snapshot per statement.
        if matches!(db, Database::Postgres(_)) {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "DELETE FROM media_transcripts WHERE account_id = $1 AND media_id IN (
                SELECT id FROM media WHERE account_id = $1 AND chat_id = $2
                UNION ALL SELECT media_id FROM media_versions WHERE account_id = $1 AND chat_id = $2)"
        ).bind(account).bind(chat).execute(&mut *tx).await?;
        let versions = sqlx::query_as::<_, Candidate>(
            "DELETE FROM media_versions WHERE account_id = $1 AND chat_id = $2
             RETURNING file_path, file_name, content_hash",
        )
        .bind(account)
        .bind(chat)
        .fetch_all(&mut *tx)
        .await?;
        let rows = sqlx::query_as::<_, Candidate>(DELETE_CHAT)
            .bind(account)
            .bind(chat)
            .fetch_all(&mut *tx)
            .await?;
        if !visible && rows.iter().chain(&versions).any(names_file) {
            // Dropping the transaction rolls every statement back.
            return Ok(hidden_root());
        }
        tx.commit().await?;
        (rows, versions)
    });
    let mut report = CleanupReport {
        deleted_records: rows.len(),
        deleted_versions: versions.len(),
        ..Default::default()
    };
    rows.extend(versions);
    worker(db, root, move |db, root| {
        if !rows.is_empty() {
            prune(db, root, rows, false, &mut report);
            // rmdir only succeeds for an empty directory.
            let _ = fs::remove_dir(root.join(chat.to_string()));
        }
        Ok(report)
    })
    .await
}

fn youtube(raw: &str) -> bool {
    let Ok(data) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    let page = &data["webpage"];
    let value = match &page["url"] {
        serde_json::Value::Null => &page["display_url"],
        serde_json::Value::String(s) if s.is_empty() => &page["display_url"],
        other => other,
    };
    let Some(value) = value.as_str() else {
        return false;
    };
    if value.contains('\\') || value.strip_prefix("//").unwrap_or(value).starts_with('/') {
        return false;
    }
    let url = if value.contains("://") {
        Url::parse(value)
    } else if value.starts_with("//") {
        Url::parse(&format!("https:{value}"))
    } else {
        Url::parse(&format!("https://{value}"))
    };
    let Ok(url) = url else { return false };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    [
        "youtube.com",
        "youtu.be",
        "youtube-nocookie.com",
        "youtubekids.com",
    ]
    .iter()
    .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

pub async fn cleanup_youtube_videos(
    db: &Database,
    root: &Path,
    account: i64,
    policy: &CleanupPolicy,
) -> Result<CleanupReport> {
    if policy.download_youtube_videos || !policy.youtube_videos_delete_existing {
        return Ok(CleanupReport::default());
    }
    let visible = root_visible(root).await?;
    let rows = with_pool!(db, pool, {
        let mut tx = pool.begin().await?;
        // Keep the selection and deletion on the same snapshot. SQLite
        // already does this, Postgres defaults to one snapshot per statement.
        if matches!(db, Database::Postgres(_)) {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *tx)
                .await?;
        }
        let mut ids = Vec::new();
        {
            let mut records = sqlx::query_as::<_, (String, String)>(
                "SELECT m.id, msg.raw_data FROM media m JOIN messages msg
                 ON msg.account_id = m.account_id AND msg.chat_id = m.chat_id AND msg.id = m.message_id
                 WHERE m.account_id = $1 AND m.type = 'webpage' AND m.mime_type IS NOT NULL
                 AND msg.raw_data IS NOT NULL"
            ).bind(account).fetch(&mut *tx);
            while let Some((id, raw)) = records.try_next().await? {
                if youtube(&raw) {
                    ids.push(id);
                }
            }
        }
        let mut rows = Vec::new();
        for id in ids {
            let deleted = sqlx::query_as::<_, Candidate>(
                "DELETE FROM media WHERE account_id = $1 AND id = $2
                 AND type = 'webpage' AND mime_type IS NOT NULL
                 RETURNING file_path, file_name, content_hash",
            )
            .bind(account)
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = deleted {
                sqlx::query(
                    "DELETE FROM media_transcripts WHERE account_id = $1 AND media_id = $2",
                )
                .bind(account)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                rows.push(row);
            }
        }
        if !visible && rows.iter().any(names_file) {
            // Dropping the transaction rolls every statement back.
            return Ok(hidden_root());
        }
        tx.commit().await?;
        rows
    });
    worker(db, root, move |db, root| {
        let mut report = CleanupReport {
            deleted_records: rows.len(),
            ..Default::default()
        };
        if !rows.is_empty() {
            prune(db, root, rows, true, &mut report);
        }
        Ok(report)
    })
    .await
}

// Resolve the directory, never the entry itself. A chat symlink and the
// shared bytes it names have independent lifetimes.
fn entry(root: &Path, stored: &str) -> io::Result<Option<PathBuf>> {
    let Some(path) = resolve_stored_media_path(root, Path::new(stored)) else {
        return Ok(None);
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(None);
    };
    match parent.canonicalize() {
        Ok(parent) => Ok(Some(parent.join(name))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Default)]
struct Candidates {
    entries: HashSet<PathBuf>,
    // Every logical name a deleted row gave the blob, and its digest.
    // find_shared_blob verifies the digest, so one path has one hash.
    blobs: HashMap<PathBuf, (BTreeSet<String>, String)>,
}

impl Candidates {
    fn count(&self) -> usize {
        self.entries.len() + self.blobs.len()
    }

    async fn exclude_references(&mut self, db: &Database, root: &Path) -> Result<()> {
        let mut hashes = HashSet::new();
        let mut names = HashSet::new();
        let basenames: HashSet<_> = self
            .entries
            .iter()
            .chain(self.blobs.keys())
            .filter_map(|p| p.file_name().map(|n| n.to_owned()))
            .collect();
        let wanted_hashes: HashSet<_> = self.blobs.values().map(|(_, hash)| hash.clone()).collect();
        // A blob is named by its logical file name, which a disambiguated
        // blob does not share with its physical basename.
        let wanted_names: HashSet<_> = self
            .blobs
            .values()
            .flat_map(|(names, _)| names.iter().cloned())
            .collect();
        // Stream once, retaining only matches. Include pending and saved rows,
        // and normalize imports and absolute paths to the same directory entry.
        with_pool!(db, pool, {
            let mut refs = sqlx::query_as::<_, Candidate>(
                "SELECT file_path, file_name, content_hash FROM media
                 UNION ALL SELECT file_path, file_name, content_hash FROM media_versions",
            )
            .fetch(pool);
            while let Some((path, name, hash)) = refs.try_next().await? {
                if let Some(path) = path
                    && let Some(base) = Path::new(&path).file_name()
                    && basenames.contains(base)
                {
                    match entry(root, &path) {
                        Ok(Some(p)) => {
                            self.entries.remove(&p);
                            self.blobs.remove(&p);
                        }
                        Ok(None) => (),
                        // The directory cannot be resolved, so this row may
                        // still name any candidate with the same basename.
                        // Keep those candidates, not the whole batch.
                        Err(_) => self.keep_named([base.to_owned()]),
                    }
                }
                if let Some(hash) = hash
                    && wanted_hashes.contains(&hash)
                {
                    hashes.insert(hash);
                }
                if let Some(name) = name
                    && wanted_names.contains(&name)
                {
                    names.insert(name);
                }
            }
        });
        self.blobs.retain(|_, (wanted, hash)| {
            !wanted.iter().any(|n| names.contains(n)) && !hashes.contains(hash)
        });
        Ok(())
    }

    fn keep_named(&mut self, names: impl IntoIterator<Item = OsString>) {
        let names: Vec<_> = names.into_iter().collect();
        let named = |p: &Path| p.file_name().is_some_and(|n| names.iter().any(|m| m == n));
        self.entries.retain(|p| !named(p.as_path()));
        self.blobs.retain(|p, _| !named(p.as_path()));
    }

    // An unreadable root or chat folder can hide any link, so it still keeps
    // every blob. A single link that cannot be resolved keeps only the blobs
    // it could name.
    fn exclude_links(&mut self, root: &Path) -> io::Result<()> {
        let shared = root.join(SHARED);
        for folder in fs::read_dir(root)? {
            let folder = folder?;
            if folder.file_name() == SHARED || !folder.file_type()?.is_dir() {
                continue;
            }
            for child in fs::read_dir(folder.path())? {
                let child = child?;
                if !child.file_type()?.is_symlink() {
                    continue;
                }
                // Hash dedup can give this link a completely different basename.
                let link = child.path();
                match link.canonicalize() {
                    Ok(target) => {
                        self.blobs.remove(&target);
                    }
                    Err(err) => {
                        if let Some(target) = shared_link_target(&link, &shared) {
                            self.blobs.remove(&target);
                        }
                        // Only a direct self-loop proves that this link cannot
                        // name another blob. A longer unresolved chain or an
                        // unreadable directory can conceal any target.
                        if err.kind() != io::ErrorKind::NotFound
                            && folder.path().join(fs::read_link(&link)?) != link
                        {
                            return Err(err);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

// A chat folder directly in the media folder may be a link to another disk:
// the backup and the listener write through it, as 9.x does. A file named
// `chat/name` there is pruned like one in the media folder. Any other path
// outside the media folder is left alone.
fn in_linked_chat_folder(root: &Path, stored: &str, path: &Path) -> bool {
    let Some(named) = resolve_stored_media_path(root, Path::new(stored)) else {
        return false;
    };
    let Some(folder) = named.parent() else {
        return false;
    };
    folder
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.parse::<i64>().is_ok())
        && folder
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .as_deref()
            == Some(root)
        && folder
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        && folder.canonicalize().ok().as_deref() == path.parent()
}

fn prune(
    db: &Database,
    root: &Path,
    rows: Vec<Candidate>,
    youtube: bool,
    report: &mut CleanupReport,
) {
    let Ok(root) = root.canonicalize() else {
        report.failed += 1;
        return;
    };
    let shared = root.join(SHARED);
    let real_shared = match shared.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => shared.clone(),
        Err(_) => {
            report.failed += 1;
            return;
        }
    };
    let mut files = Candidates::default();
    for (stored, name, hash) in rows {
        let path = match stored.as_deref().map(|p| entry(&root, p)).transpose() {
            Ok(p) => p.flatten(),
            Err(_) => {
                report.failed += 1;
                continue;
            }
        };
        if let Some(path) = path
            && (path.starts_with(&root)
                || stored
                    .as_deref()
                    .is_some_and(|s| in_linked_chat_folder(&root, s, &path)))
            && !path.starts_with(&shared)
            && !path.starts_with(&real_shared)
            && (youtube || path.exists())
        {
            files.entries.insert(path);
        }
        if youtube
            && let (Some(name), Some(hash)) = (name, hash)
            && !hash.is_empty()
            && !name.contains(['/', '\\'])
            // Two digests can share a bucket and a basename; the second
            // blob then has a disambiguated name. Select by content.
            && let Some(blob) = find_shared_blob(&shared, &name, &hash)
            && blob.symlink_metadata().is_ok_and(|m| m.is_file())
            && let Ok(real) = blob.canonicalize()
            && real.starts_with(&shared)
        {
            files
                .blobs
                .entry(real)
                .or_insert_with(|| (BTreeSet::new(), hash))
                .0
                .insert(name);
        }
    }
    let count = files.count();
    if count == 0 {
        return;
    }
    if wait(files.exclude_references(db, &root)).is_err() {
        report.failed += 1;
        report.kept += count;
        return;
    }
    report.kept += count - files.count();
    for path in files.entries.drain() {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_symlink() && fs::remove_file(&path).is_ok() => {
                report.deleted_symlinks += 1
            }
            Ok(meta) if meta.is_file() && fs::remove_file(&path).is_ok() => {
                report.freed_bytes += meta.len();
                report.deleted_files += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            _ => report.failed += 1,
        }
    }
    if files.blobs.is_empty() {
        return;
    }
    let before = files.blobs.len();
    if files.exclude_links(&root).is_err() {
        report.failed += 1;
        report.kept += before;
        return;
    }
    report.kept += before - files.blobs.len();
    for (path, (_, hash)) in files.blobs {
        if let Ok(meta) = path.symlink_metadata()
            && meta.is_file()
            && compute_file_hash(&path).is_ok_and(|digest| digest == hash)
            && fs::remove_file(path).is_ok()
        {
            report.deleted_blobs += 1;
            report.freed_bytes += meta.len();
        } else {
            report.kept += 1;
        }
    }
}
