//! The SQLite viewer and sender can share an atomically published bearer token.

/// Prefer an explicit INTERNAL_PUSH_SECRET. On Unix, fall back to a private
/// file next to an on-disk SQLite database. Filesystem errors yield no token.
/// This performs blocking I/O and is intended for application startup.
pub fn resolve_internal_push_secret(database_url: &str, explicit: Option<&str>) -> Option<String> {
    if let Some(token) = explicit.filter(|s| !s.is_empty()) {
        return Some(token.to_owned());
    }
    #[cfg(unix)]
    {
        let (scheme, path) = database_url.split_once(":///")?;
        // Split off the query before decoding a literal '?' in the filename, as SQLx does.
        let path = path.split_once('?').map_or(path, |(file, _)| file);
        if !scheme.starts_with("sqlite") || path.is_empty() || path.starts_with(":memory:") {
            return None;
        }
        let filename = percent_encoding::percent_decode_str(path);
        let db = std::path::absolute(filename.decode_utf8().ok()?.as_ref()).ok()?;
        unix::resolve(db.parent()?).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = database_url;
        None
    }
}

#[cfg(unix)]
mod unix {
    use std::{
        fs::{OpenOptions, Permissions},
        io::{self, Read, Write},
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
        path::Path,
    };

    fn read(path: &Path) -> io::Result<String> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if meta.permissions().mode() & 0o077 != 0 {
            file.set_permissions(Permissions::from_mode(0o600))?;
        }
        let mut token = String::new();
        file.read_to_string(&mut token)?;
        let token = token.trim();
        if token.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(token.to_owned())
    }

    pub(super) fn resolve(dir: &Path) -> io::Result<String> {
        let path = dir.join(".push-secret");
        match read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            result => return result,
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.as_file()
            .set_permissions(Permissions::from_mode(0o600))?;
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| io::ErrorKind::Other)?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        tmp.write_all(token.as_bytes())?;
        tmp.as_file().sync_all()?;
        // Link only a complete file. A racing publisher wins without being overwritten.
        match std::fs::hard_link(tmp.path(), &path) {
            Ok(()) => Ok(token),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read(&path),
            Err(e) => Err(e),
        }
    }
}
