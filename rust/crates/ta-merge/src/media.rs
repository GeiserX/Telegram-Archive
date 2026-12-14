use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};

use crate::{
    MergeError, Result,
    db::{Db, Record, int},
    refused,
};

#[derive(Default, Debug, PartialEq, Eq)]
pub struct MediaPlan {
    pub files: u64,
    pub blobs: u64,
    pub links: u64,
    pub bytes: u64,
    pub present: u64,
    pub missing: u64,
    pub avatars: u64,
    pub avatars_present: u64,
    pub avatars_kept: u64,
    pub emoji: u64,
    pub emoji_present: u64,
}

pub fn media_relative_path(stored: &str) -> Option<String> {
    let path = stored.replace('\\', "/");
    let windows = matches!(path.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..]);
    let path = if windows || path.starts_with('/') {
        path.rsplit_once("/media/")?.1
    } else {
        &path
    };
    if path.is_empty()
        || path.starts_with('/')
        || path.split('/').any(|p| p == "..")
        || Path::new(path).is_absolute()
    {
        return None;
    }
    Some(path.to_owned())
}

pub(crate) fn emoji_file(root: &Path, name: &str) -> Option<PathBuf> {
    let (id, ext) = name.split_once('.')?;
    if !(1..=19).contains(&id.len())
        || !id.bytes().all(|b| b.is_ascii_digit())
        || !matches!(ext, "webp" | "webm" | "tgs")
    {
        return None;
    }
    let path = root.join("_emoji").join(name);
    let meta = path.symlink_metadata().ok()?;
    (meta.is_file()
        && meta.len() > 0
        && path
            .canonicalize()
            .ok()?
            .starts_with(root.canonicalize().ok()?))
    .then_some(path)
}

fn hash(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    // sha2 0.11 no longer implements io::Write, so feed the hasher by hand.
    let mut digest = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => digest.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(hex::encode(digest.finalize()))
}

fn same_content(path: &Path, expected: &str) -> bool {
    path.is_file() && hash(path).is_ok_and(|actual| actual == expected)
}

fn exists(path: &Path) -> bool {
    path.is_symlink() || path.exists()
}

fn copy_new_file(source: &Path, dest: &Path) -> Result<()> {
    let dir = dest.parent().ok_or(MergeError::File)?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut file = fs::File::open(source)?;
    io::copy(&mut file, &mut tmp)?;
    let meta = file.metadata()?;
    tmp.as_file().set_modified(meta.modified()?)?;
    tmp.as_file().set_permissions(meta.permissions())?;
    tmp.persist_noclobber(dest).map_err(|err| {
        if err.error.kind() == io::ErrorKind::AlreadyExists {
            refused("a media file appeared in the target while the merge was copying it")
        } else {
            MergeError::File
        }
    })?;
    Ok(())
}

struct Copier<'a> {
    source: PathBuf,
    shared: PathBuf,
    target: &'a Path,
    new_ids: &'a str,
    write: bool,
    plan: MediaPlan,
    planned: HashSet<PathBuf>,
    blobs: HashMap<String, PathBuf>,
}

impl Copier<'_> {
    fn present(&self, dest: &Path) -> bool {
        self.planned.contains(dest) || exists(dest)
    }

    fn check_parent(&self, dest: &Path) -> Result<()> {
        // The configured media root may be an alias. A child directory
        // must not redirect a newly created file outside it.
        for dir in dest.ancestors().skip(1).take_while(|p| *p != self.target) {
            if dir.is_symlink() && !dir.canonicalize()?.starts_with(self.target.canonicalize()?) {
                return Err(refused("a media destination is outside the target folder"));
            }
        }
        Ok(())
    }

    fn copy(&mut self, src: &Path, dest: &Path) -> Result<()> {
        self.check_parent(dest)?;
        self.plan.bytes += src.metadata()?.len();
        if self.write {
            copy_new_file(src, dest)?;
        } else {
            self.planned.insert(dest.to_owned());
        }
        Ok(())
    }

    async fn blob(&mut self, db: &mut Db, src: &Path, digest: &str) -> Result<PathBuf> {
        let shared = self.target.join("_shared");
        if let Some(found) = self.blobs.get(digest) {
            // A planned blob has no target bytes yet. Its relative path mirrors
            // the first source blob, which can differ from this row's file.
            if self.planned.contains(found) {
                let first = self
                    .shared
                    .join(found.strip_prefix(&shared).map_err(|_| MergeError::File)?);
                if first != src && (!same_content(&first, digest) || !same_content(src, digest)) {
                    return Err(refused(
                        "source blobs with the same stored hash have inconsistent content",
                    ));
                }
            }
            return Ok(found.clone());
        }
        let names = db
            .strings(
                format!(
                    "SELECT DISTINCT file_name FROM media
            WHERE content_hash=$1 AND account_id NOT IN ({}) ORDER BY file_name",
                    self.new_ids
                ),
                &[digest],
            )
            .await?;
        for name in names.iter().flatten() {
            let Some(base) = Path::new(name).file_name() else {
                continue;
            };
            let found = digest
                .get(..2)
                .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|bucket| shared.join(bucket).join(base))
                .filter(|p| exists(p))
                .unwrap_or_else(|| shared.join(base));
            if same_content(&found, digest) {
                self.blobs.insert(digest.into(), found.clone());
                return Ok(found);
            }
        }
        let dest = shared.join(
            src.strip_prefix(&self.shared)
                .map_err(|_| MergeError::File)?,
        );
        if !self.present(&dest) {
            self.copy(src, &dest)?;
            self.plan.blobs += 1;
        } else if !self.planned.contains(&dest) && !same_content(&dest, digest) {
            return Err(refused(
                "a shared media file in the target has the same name as a different source file",
            ));
        }
        self.blobs.insert(digest.into(), dest.clone());
        Ok(dest)
    }

    async fn place(&mut self, db: &mut Db, row: Record) -> Result<()> {
        let Some(relative) = row["file_path"]
            .as_str()
            .and_then(media_relative_path)
            .filter(|path| exists(&self.source.join(path)))
        else {
            self.plan.missing += u64::from(row["downloaded"] == 1);
            return Ok(());
        };
        let entry = self.source.join(&relative);
        if !entry.is_file() {
            self.plan.missing += 1;
            return Ok(());
        }
        let src = entry.canonicalize()?;
        let dest = self.target.join(relative);
        let link = entry.is_symlink() && src.starts_with(&self.shared);
        let stored = row["content_hash"].as_str().filter(|s| !s.is_empty());
        let digest = || stored.map_or_else(|| hash(&src), |value| Ok(value.to_owned()));
        let blob = if link {
            Some(self.blob(db, &src, &digest()?).await?)
        } else {
            None
        };
        // A retry can find an old copy matching the database hash even though
        // the source file has since changed. Check both sides before reuse.
        // Fresh copies need no extra read. The source is stopped for both passes.
        let present = self.present(&dest);
        if !self.write
            && let Some(expected) = stored
            && (present || blob.as_ref().is_some_and(|p| !self.planned.contains(p)))
            && hash(&src)? != expected
        {
            return Err(refused(
                "a source media file no longer matches its stored hash",
            ));
        }
        if present {
            if !self.planned.contains(&dest) && !same_content(&dest, &digest()?) {
                return Err(refused(
                    "a media file in the target has the same name as a different source file",
                ));
            }
            self.plan.present += 1;
        } else if let Some(blob) = blob {
            self.check_parent(&dest)?;
            if self.write {
                let dir = dest.parent().ok_or(MergeError::File)?;
                fs::create_dir_all(dir)?;
                // An in-root directory alias can sit at another depth. The link
                // resolves from the real directory, so compute it from there.
                let blob = blob.canonicalize()?;
                let path =
                    pathdiff::diff_paths(&blob, dir.canonicalize()?).ok_or(MergeError::File)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(path, &dest)?;
                #[cfg(windows)]
                std::os::windows::fs::symlink_file(path, &dest)?;
                if dest.canonicalize().ok() != Some(blob) {
                    let _ = fs::remove_file(&dest);
                    return Err(refused("a new media link does not reach its shared file"));
                }
            } else {
                self.planned.insert(dest);
            }
            self.plan.links += 1;
        } else {
            self.copy(&src, &dest)?;
            self.plan.files += 1;
        }
        Ok(())
    }

    fn extras(&mut self, owners: &HashSet<i64>) -> Result<()> {
        for folder in ["avatars/users", "avatars/chats", "_emoji"] {
            let dir = self.source.join(folder);
            if !dir.is_dir() {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let dest = self.target.join(folder).join(&name);
                if folder == "_emoji" {
                    let Some(src) = emoji_file(&self.source, &name) else {
                        continue;
                    };
                    if self.present(&dest) {
                        self.plan.emoji_present += 1;
                    } else {
                        self.copy(&src, &dest)?;
                        self.plan.emoji += 1;
                    }
                } else {
                    let Some((id, _)) = name.split_once(['_', '.']) else {
                        continue;
                    };
                    let src = entry.path();
                    if !id.parse::<i64>().is_ok_and(|i| owners.contains(&i)) || !src.is_file() {
                        continue;
                    }
                    if !self.present(&dest) {
                        self.copy(&src, &dest)?;
                        self.plan.avatars += 1;
                    } else if self.planned.contains(&dest) || same_content(&dest, &hash(&src)?) {
                        self.plan.avatars_present += 1;
                    } else {
                        self.plan.avatars_kept += 1;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Media rows imported without their file: (table, source account, row id).
pub(crate) type Pending = HashSet<(&'static str, i64, String)>;

pub(crate) fn row_id(row: &Record) -> String {
    match &row["id"] {
        serde_json::Value::String(id) => id.clone(),
        other => other.to_string(),
    }
}

// Python's stored file-id rule (`_STORED_FILE_ID_RE`): a name that starts
// with a Telegram photo or document id names the same Telegram file in every
// chat and account. Those ids are random 64-bit numbers, so a real one has 15
// to 20 digits, then `.` or `_`. A shorter number is a timestamp or an older
// message-id name, which differs per chat.
fn telegram_file_name(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or_default();
    let name = name.strip_prefix('-').unwrap_or(name).as_bytes();
    let digits = name.iter().take_while(|b| b.is_ascii_digit()).count();
    (15..=20).contains(&digits) && matches!(name.get(digits), Some(b'.' | b'_'))
}

/// Rows whose file the merge cannot bring across keep their path only when
/// the target file at that path is provably the same file. Chat folders are
/// shared by accounts, so any other file there can belong to another account.
/// Such rows are imported as pending so the target's backup fetches them.
pub(crate) async fn pending(
    source: &mut Db,
    root: Option<&Path>,
    dest: &Path,
    selected: &str,
) -> Result<Pending> {
    let root = root.map(Path::canonicalize).transpose()?;
    let mut pending = Pending::new();
    for table in ["media", "media_versions"] {
        let mut rows = source.stream(format!(
            "SELECT account_id,id,file_path,content_hash FROM {table}
            WHERE account_id IN ({selected}) AND file_path IS NOT NULL ORDER BY account_id,id"
        ));
        while let Some(row) = rows.try_next().await? {
            let Some(relative) = row["file_path"].as_str().and_then(media_relative_path) else {
                continue;
            };
            let copied = root.as_ref().is_some_and(|root| {
                let entry = root.join(&relative);
                exists(&entry) && entry.is_file()
            });
            let target = dest.join(&relative);
            if copied || !exists(&target) {
                continue;
            }
            // A known hash decides alone, as in Python's `media_integrity`
            // `_matches`. Only a row without one can rely on its file-id name.
            let same = match row["content_hash"].as_str().filter(|s| !s.is_empty()) {
                Some(digest) => same_content(&target, digest),
                None => telegram_file_name(&relative),
            };
            if !same {
                pending.insert((table, int(&row, "account_id")?, row_id(&row)));
            }
        }
    }
    Ok(pending)
}

pub(crate) async fn pass(
    source: &mut Db,
    target: &mut Db,
    root: &Path,
    dest: &Path,
    selected: &str,
    new_ids: &str,
    write: bool,
) -> Result<MediaPlan> {
    let root = root.canonicalize()?;
    let shared = root.join("_shared");
    let mut copier = Copier {
        source: root,
        shared: shared.canonicalize().unwrap_or(shared),
        target: dest,
        new_ids,
        write,
        plan: MediaPlan::default(),
        planned: HashSet::new(),
        blobs: HashMap::new(),
    };
    for table in ["media", "media_versions"] {
        let mut rows = source.stream(format!(
            "SELECT file_path,content_hash,downloaded FROM {table}
            WHERE account_id IN ({selected}) AND file_path IS NOT NULL ORDER BY account_id,id"
        ));
        while let Some(row) = rows.try_next().await? {
            copier.place(target, row).await?;
        }
    }
    let mut owners = HashSet::new();
    let mut rows = source.stream(format!("SELECT id FROM chats WHERE account_id IN ({selected})
        UNION SELECT sender_id FROM messages WHERE account_id IN ({selected}) AND sender_id IS NOT NULL"));
    while let Some(row) = rows.try_next().await? {
        owners.insert(int(&row, "id")?);
    }
    copier.extras(&owners)?;
    Ok(copier.plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_existing_name_is_never_replaced_and_temporary_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dest = dir.path().join("target");
        fs::write(&src, b"source").unwrap();
        fs::write(&dest, b"target").unwrap();
        assert!(matches!(
            copy_new_file(&src, &dest),
            Err(MergeError::Refused(_))
        ));
        assert_eq!(fs::read(&dest).unwrap(), b"target");
        assert!(copy_new_file(&dir.path().join("missing"), &dest).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
