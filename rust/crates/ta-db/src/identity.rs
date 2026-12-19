// SPDX-License-Identifier: GPL-3.0-or-later
//! An advisory marker on the archive mount identifies the database independently
//! of the viewer's connection. Never use the marker to select a database.
use crate::{Database, Error, HEAD, Result, schema::Session, settings::archive_url};
use serde_json::{Value, json};
use sqlx::{postgres::PgConnectOptions, sqlite::SqliteConnectOptions};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};

const MARKER: &str = ".telegram-archive-database.json";

fn postgres(opts: &PgConnectOptions, name: &str, revision: &str) -> Value {
    let socket = opts.get_socket().and_then(|s| s.to_str());
    let host = socket.unwrap_or_else(|| opts.get_host());
    let mut value = json!({"kind":"postgres","host":host,"port":opts.get_port(),"database":name,"revision":revision});
    // Over TCP, `hostaddr` picks the address instead of resolving `host`.
    // Add it only when set, so earlier markers stay comparable. The lossy
    // URL is read for this one parameter and never stored.
    if socket.is_none()
        // Render a copy with a plain role and host: SQLx writes both into the
        // URL without escaping them, and a `:` or `/` there makes it invalid.
        && let Some((_, addr)) = sqlx::ConnectOptions::to_url_lossy(
            &opts.clone().username("archive").password("").host("localhost"),
        )
                .query_pairs()
            .find(|(key, _)| key == "hostaddr")
    {
        value["hostaddr"] = Value::String(addr.into_owned());
    }
    value
}

fn sqlite(file: &Path, revision: &str) -> Result<Value> {
    let file = fs::canonicalize(file)
        // A missing file can still have a parent reached through a symlink
        // (for example /var on macOS). Keep that path comparable with the marker.
        .or_else(|_| match (file.parent(), file.file_name()) {
            (Some(dir), Some(name)) => fs::canonicalize(dir).map(|dir| dir.join(name)),
            _ => std::path::absolute(file),
        })
        .or_else(|_| std::path::absolute(file))
        .map_err(|_| Error::Open)?;
    let file = file.to_str().ok_or(Error::InvalidUrl)?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(file)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| json!({"device":m.dev(),"inode":m.ino()}))
    };
    #[cfg(not(unix))]
    let identity = Value::Null;
    Ok(json!({"kind":"sqlite","file":file,"revision":revision,"identity":identity}))
}

// Identical absolute paths do not establish identity across container mounts.
// Old markers and platforms without comparable file IDs remain advisory.
fn same(saved: &Value, actual: &Value) -> Option<bool> {
    if saved["kind"] != "sqlite" || actual["kind"] != "sqlite" {
        return Some(saved == actual);
    }
    if saved["file"] != actual["file"] || saved["revision"] != actual["revision"] {
        return Some(false);
    }
    let id = |value: &Value| {
        Some((
            value["identity"]["device"].as_u64()?,
            value["identity"]["inode"].as_u64()?,
        ))
    };
    Some(id(saved)? == id(actual)?)
}

/// The reader refuses a larger marker.
const MARKER_LIMIT: usize = 16384;

/// Serialize a marker once, and refuse one the reader would refuse.
fn marker_bytes(value: &Value) -> Result<Vec<u8>> {
    let bytes = value.to_string().into_bytes();
    if bytes.len() > MARKER_LIMIT {
        return Err(Error::Open);
    }
    Ok(bytes)
}

fn read(root: &Path) -> Option<Value> {
    let path = root.join(MARKER);
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MARKER_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MARKER_LIMIT {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value["revision"].as_str()?;
    match value["kind"].as_str()? {
        "postgres" => {
            value["database"].as_str()?;
            value["host"].as_str()?;
            value["port"].as_u64()?;
        }
        "sqlite" => {
            value["file"].as_str()?;
        }
        _ => return None,
    }
    Some(value)
}

impl Database {
    async fn location(&self) -> Result<Option<Value>> {
        match self {
            Self::Sqlite(pool) => {
                let mut conn = pool.acquire().await?;
                let file: String =
                    sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
                        .fetch_one(&mut *conn)
                        .await?;
                if file.is_empty() {
                    return Err(Error::InvalidUrl);
                }
                Session::Sqlite(&mut conn)
                    .stamp()
                    .await?
                    .map(|rev| sqlite(Path::new(&file), &rev))
                    .transpose()
            }
            Self::Postgres(pool) => {
                let mut conn = pool.acquire().await?;
                let name: String = sqlx::query_scalar("SELECT current_database()::text")
                    .fetch_one(&mut *conn)
                    .await?;
                Ok(Session::Postgres(&mut conn)
                    .stamp()
                    .await?
                    .map(|rev| postgres(&pool.connect_options(), &name, &rev)))
            }
        }
    }

    /// Publish only after the backup has opened and checked the archive.
    pub async fn record_backup_database(&self, root: &Path) -> Result<()> {
        let value = self.location().await?.ok_or(Error::Open)?;
        #[cfg(unix)]
        let readable = {
            use std::os::unix::fs::PermissionsExt;
            root.join(MARKER)
                .symlink_metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o777 == 0o644)
        };
        #[cfg(not(unix))]
        let readable = true;
        if readable && read(root).as_ref() == Some(&value) {
            return Ok(());
        }
        let bytes = marker_bytes(&value)?;
        let mut staged = tempfile::NamedTempFile::new_in(root).map_err(|_| Error::Open)?;
        staged.write_all(&bytes).map_err(|_| Error::Open)?;
        // The marker contains no credentials. A separately run viewer may
        // mount the archive read-only under another UID.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            staged
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))
                .map_err(|_| Error::Open)?;
        }
        staged.as_file().sync_all().map_err(|_| Error::Open)?;
        staged.persist(root.join(MARKER)).map_err(|_| Error::Open)?;
        Ok(())
    }

    /// `migrate` may run against another database than the running backup.
    /// Record this database only when the root has no marker yet, or when
    /// the marker names this database at another revision. Never replace the
    /// record of another database.
    pub async fn record_migrated_database(&self, root: &Path) -> Result<()> {
        if let Some(mut saved) = read(root) {
            let actual = self.location().await?.ok_or(Error::Open)?;
            saved["revision"] = actual["revision"].clone();
            if same(&saved, &actual) != Some(true) {
                return Ok(());
            }
        }
        self.record_backup_database(root).await
    }

    /// Whether this connection's database is the one the backup last recorded.
    /// A match is best-effort: the revision comes from the backup's open
    /// connection, but the SQLite file identity comes from the path when the
    /// marker is written. If the path is replaced while the backup keeps a
    /// connection open, a later marker can name the replacement, and a viewer
    /// opened on it with the same revision gets a false match. Nothing may use
    /// a match to select or trust a database until the identity is bound to
    /// the opened file.
    pub async fn backup_database_matches(&self, root: &Path) -> Result<Option<bool>> {
        let Some(saved) = read(root) else {
            return Ok(None);
        };
        let Some(actual) = self.location().await? else {
            return Ok(Some(false));
        };
        Ok(same(&saved, &actual))
    }

    /// A configuration command only parses the target. Do not open a connection,
    /// initialize SQLite or create a missing path.
    pub fn configured_backup_matches(config: &ta_config::Config) -> Result<Option<bool>> {
        let Some(saved) = read(&config.backup_path) else {
            return Ok(None);
        };
        let url = archive_url(&config.database_path, |k| {
            config.database_option(k).map(str::to_owned)
        })?;
        let (scheme, rest) = url.split_once(':').ok_or(Error::InvalidUrl)?;
        let expected = if matches!(scheme, "sqlite" | "sqlite+aiosqlite") {
            let opts = crate::connect::sqlite_target(rest)
                .parse::<SqliteConnectOptions>()
                .map_err(|_| Error::InvalidUrl)?;
            // A memory database is not the file it names: nothing to compare.
            // Otherwise compare the file the live connection opens.
            let Some(file) = crate::connect::sqlite_file(&opts)? else {
                return Ok(None);
            };
            sqlite(&file, HEAD)?
        } else {
            let opts = crate::postgres_options(&url)?;
            let Some(name) = opts.get_database() else {
                return Ok(None);
            };
            postgres(&opts, name, HEAD)
        };
        Ok(same(&saved, &expected))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching_sqlite_paths_need_file_identity() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.db");
        fs::write(&file, b"first").unwrap();
        let original = sqlite(&file, HEAD).unwrap();
        let mut legacy = original.clone();
        legacy.as_object_mut().unwrap().remove("identity");
        assert_eq!(same(&legacy, &original), None);
        fs::rename(&file, dir.path().join("other")).unwrap();
        assert_eq!(same(&original, &sqlite(&file, HEAD).unwrap()), None);
        fs::write(&file, b"second").unwrap();
        let other = sqlite(&file, HEAD).unwrap();
        assert_eq!(
            same(&original, &other),
            if cfg!(unix) { Some(false) } else { None }
        );
        assert_eq!(
            same(&other, &other),
            if cfg!(unix) { Some(true) } else { None }
        );
        assert_eq!(same(&original, &sqlite(&file, "043").unwrap()), Some(false));
    }

    #[tokio::test]
    async fn copying_an_archive_changes_its_location_without_changing_its_marker() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.db");
        let copy = dir.path().join("copy.db");
        let db = Database::connect(&format!("sqlite:///{}", source.display()))
            .await
            .unwrap();
        db.migrate().await.unwrap();
        assert_eq!(db.backup_database_matches(dir.path()).await.unwrap(), None);
        db.record_backup_database(dir.path()).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let marker = dir.path().join(MARKER);
            assert_eq!(
                marker.metadata().unwrap().permissions().mode() & 0o777,
                0o644
            );
            fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
            db.record_backup_database(dir.path()).await.unwrap();
            assert_eq!(
                marker.metadata().unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        db.record_backup_database(dir.path()).await.unwrap();
        let empty = Database::connect(&format!(
            "sqlite:///{}",
            dir.path().join("empty.db").display()
        ))
        .await
        .unwrap();
        empty.initialize_viewer().await.unwrap();
        assert_eq!(
            empty.backup_database_matches(dir.path()).await.unwrap(),
            Some(false)
        );
        assert!(empty.record_backup_database(dir.path()).await.is_err());
        empty.close().await;
        assert_eq!(
            db.backup_database_matches(dir.path()).await.unwrap(),
            cfg!(unix).then_some(true)
        );
        db.close().await;
        std::fs::copy(source, &copy).unwrap();
        let second = Database::connect(&format!("sqlite:///{}", copy.display()))
            .await
            .unwrap();
        assert_eq!(
            second.backup_database_matches(dir.path()).await.unwrap(),
            Some(false)
        );
        assert_eq!(
            second.backup_database_matches(dir.path()).await.unwrap(),
            Some(false)
        );
        second.record_backup_database(dir.path()).await.unwrap();
        assert_eq!(
            second.backup_database_matches(dir.path()).await.unwrap(),
            cfg!(unix).then_some(true)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_migration_never_replaces_another_databases_record() {
        let dir = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            let url = format!("sqlite:///{}", dir.path().join(name).display());
            async move { Database::connect(&url).await.unwrap() }
        };
        let backup = open("backup.db").await;
        backup.migrate().await.unwrap();
        backup.record_backup_database(dir.path()).await.unwrap();
        let other = open("other.db").await;
        other.migrate().await.unwrap();
        other.record_migrated_database(dir.path()).await.unwrap();
        let root = dir.path();
        assert_eq!(
            backup.backup_database_matches(root).await.unwrap(),
            Some(true)
        );
        assert_eq!(
            other.backup_database_matches(root).await.unwrap(),
            Some(false)
        );
        // The same database at an older revision is updated.
        let mut stale = read(dir.path()).unwrap();
        stale["revision"] = "001".into();
        fs::write(dir.path().join(MARKER), stale.to_string()).unwrap();
        assert_eq!(
            backup.backup_database_matches(root).await.unwrap(),
            Some(false)
        );
        backup.record_migrated_database(dir.path()).await.unwrap();
        assert_eq!(
            backup.backup_database_matches(root).await.unwrap(),
            Some(true)
        );
        // Without a marker, a migration publishes one.
        fs::remove_file(dir.path().join(MARKER)).unwrap();
        other.record_migrated_database(dir.path()).await.unwrap();
        assert_eq!(
            other.backup_database_matches(root).await.unwrap(),
            Some(true)
        );
        backup.close().await;
        other.close().await;
    }

    #[test]
    fn offline_check_never_opens_the_target_or_publishes_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let url = "postgresql://synthetic:private@db.invalid:5432/demo";
        let opts = crate::postgres_options(url).unwrap();
        let identity = postgres(&opts, "demo", HEAD);
        assert!(!identity.to_string().contains("private"));
        assert!(!identity.to_string().contains("synthetic"));
        let cfg = |url: &str| {
            ta_config::Config::from_map([
                ("BACKUP_PATH", dir.path().to_str().unwrap()),
                ("DATABASE_URL", url),
            ])
            .unwrap()
        };
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            None
        );
        let file = dir.path().join(MARKER);
        fs::write(&file, "{}").unwrap();
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            None
        );
        fs::write(&file, identity.to_string()).unwrap();
        assert_eq!(
            Database::configured_backup_matches(&cfg(url)).unwrap(),
            Some(true)
        );
        assert_eq!(
            Database::configured_backup_matches(&cfg("postgresql://db.invalid/different")).unwrap(),
            Some(false)
        );
        assert_eq!(
            Database::configured_backup_matches(&cfg("sqlite:///unused.db")).unwrap(),
            Some(false)
        );
        assert_eq!(fs::read_to_string(file).unwrap(), identity.to_string());
    }

    #[test]
    fn a_marker_the_reader_would_refuse_is_never_written() {
        let marker = |host: &str| json!({"kind":"postgres","host":host,"port":5432,"database":"demo","revision":"044","hostaddr":"192.0.2.1"});
        assert!(marker_bytes(&marker(&"h".repeat(17000))).is_err());
        // Control: an ordinary host fits, and the reader takes back the bytes.
        let dir = tempfile::tempdir().unwrap();
        let ordinary = marker(&"h".repeat(128));
        fs::write(dir.path().join(MARKER), marker_bytes(&ordinary).unwrap()).unwrap();
        assert_eq!(read(dir.path()), Some(ordinary));
    }

    #[test]
    fn identity_tells_addresses_and_memory_targets_apart() {
        let id = |url: &str| {
            let opts = crate::postgres_options(url).unwrap();
            postgres(&opts, "demo", HEAD)
        };
        let base = "postgresql://synthetic:private@db.invalid:5432/demo";
        let first = id(&format!("{base}?hostaddr=192.0.2.1"));
        assert_ne!(first, id(&format!("{base}?hostaddr=192.0.2.2")));
        assert_ne!(first, id(base));
        assert!(!first.to_string().contains("private"));
        // Control: without hostaddr the identity keeps its earlier shape, so
        // markers written before stay comparable.
        assert_eq!(
            id(base),
            json!({"kind":"postgres","host":"db.invalid","port":5432,"database":"demo","revision":HEAD})
        );
        // A role name with URL syntax in it must not break the lookup.
        let odd =
            id("postgresql://test%3Arole%2Fname:p%40ss@db.invalid:5432/demo?hostaddr=192.0.2.1");
        assert_eq!(odd["hostaddr"], "192.0.2.1");
        assert_eq!(odd["host"], "db.invalid");
        assert!(
            id("postgresql://test%3Arole%2Fname@db.invalid:5432/demo")
                .get("hostaddr")
                .is_none()
        );
        // A host with URL syntax in it must not break the lookup either.
        let host =
            id("postgresql://db.invalid/demo?host=bad%3Ahost&hostaddr=192.0.2.1&sslmode=disable");
        assert_eq!(host["host"], "bad:host");
        assert_eq!(host["hostaddr"], "192.0.2.1");
        // A Unix socket still decides the route when it is set.
        let socket = id("postgresql://synthetic@/demo?host=%2Ftmp%2Fpg&hostaddr=192.0.2.1");
        assert_eq!(socket["host"], "/tmp/pg");
        assert!(socket.get("hostaddr").is_none());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.db");
        fs::write(&file, b"archive").unwrap();
        fs::write(
            dir.path().join(MARKER),
            sqlite(&file, HEAD).unwrap().to_string(),
        )
        .unwrap();
        let cfg = |url: String| {
            ta_config::Config::from_map([
                ("BACKUP_PATH", dir.path().to_str().unwrap().to_owned()),
                ("DATABASE_URL", url),
            ])
            .unwrap()
        };
        let disk = format!("sqlite:///{}", file.display());
        assert_eq!(
            Database::configured_backup_matches(&cfg(disk.clone())).unwrap(),
            cfg!(unix).then_some(true)
        );
        for memory in ["?mode=memory", "?mode=memory&cache=private", "?vfs=memdb"] {
            assert_eq!(
                Database::configured_backup_matches(&cfg(format!("{disk}{memory}"))).unwrap(),
                None,
                "{memory}"
            );
        }
        // An encoded `:memory:` is the file the live connection opens in the
        // working folder, so it is compared: it is not this archive.
        assert_eq!(
            Database::configured_backup_matches(&cfg("sqlite:///%3Amemory%3A".into())).unwrap(),
            Some(false)
        );
    }
}
