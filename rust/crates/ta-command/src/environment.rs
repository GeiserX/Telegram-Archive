//! A process-local view for handlers, including those that need database
//! settings outside Config. No mutation of the process environment.
use regex::{Captures, Regex};
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};
use ta_config::v10::{Loaded, Role};

use crate::{Command, HandlerResult};

/// The settings of one invocation: [crate::run] consumes them. Build a new
/// one for the next command.
#[derive(Default)]
pub struct Environment {
    values: BTreeMap<String, String>,
    source: Source,
}

/// Where the values came from. A loaded configuration is final, so it never
/// takes a .env file on top.
#[derive(Default)]
enum Source {
    #[default]
    Given,
    /// Look for a .env file from this folder upwards at startup.
    Dotenv(PathBuf),
    /// The loader has read every source. These are its warnings.
    Loaded {
        all: Vec<String>,
        database: Vec<String>,
    },
}

impl Environment {
    /// Use the process environment and defer dotenv discovery until startup.
    pub fn process() -> Self {
        Self::with_dotenv(
            env::vars_os().filter_map(|(k, v)| {
                Some((k.into_string().ok()?, v.to_string_lossy().into_owned()))
            }),
            ".",
        )
    }

    /// An isolated invocation. No implicit environment reads or file discovery.
    pub fn from_map(
        values: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        Self {
            values: values
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            source: Source::Given,
        }
    }

    /// The given values, and the nearest .env file from `directory` upwards
    /// for the names they leave out.
    pub fn with_dotenv(
        values: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
        directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            source: Source::Dotenv(directory.into()),
            ..Self::from_map(values)
        }
    }

    /// The settings and the warnings of a loaded configuration. [crate::run]
    /// prints those warnings, so the caller must not.
    pub fn from_loaded(loaded: &Loaded) -> Self {
        Self {
            source: Source::Loaded {
                all: loaded.report.warnings.clone(),
                database: loaded.database_warnings(),
            },
            ..Self::from_map(loaded.effective())
        }
    }

    /// The loader's warnings that apply to this command: none for help, and
    /// only those about the database for a migration. Given values go through
    /// the loader's own validation here, so both ways to start report the same.
    pub(crate) fn warnings(&self, command: &HandlerResult<Option<Command>>) -> Vec<String> {
        if matches!(command, Ok(None)) {
            return vec![];
        }
        let database_only = matches!(command, Ok(Some(Command::Migrate { .. })));
        match &self.source {
            Source::Loaded { database, .. } if database_only => database.clone(),
            Source::Loaded { all, .. } => all.clone(),
            Source::Given | Source::Dotenv(_) => {
                Loaded::from_values(Role::Backup, self.values.clone(), database_only)
                    .report
                    .warnings
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn values(&self) -> &BTreeMap<String, String> {
        &self.values
    }

    /// Select and create the folders of `--data-dir`.
    pub(crate) fn data_dir(&mut self, path: &str) -> Result<(), (PathBuf, io::Error)> {
        let (backup, session) =
            data_dir_paths(path).map_err(|error| (PathBuf::from(path), error))?;
        self.values
            .insert("BACKUP_PATH".into(), backup.to_string_lossy().into_owned());
        self.values
            .insert("SESSION_DIR".into(), session.to_string_lossy().into_owned());
        fs::create_dir_all(&backup).map_err(|error| (backup, error))?;
        fs::create_dir_all(&session).map_err(|error| (session, error))
    }

    /// The settings of backfill-topics: only this chat, and only its history.
    pub(crate) fn topics(&mut self, chat_id: String) {
        for key in ["DOWNLOAD_MEDIA", "SYNC_DELETIONS_EDITS", "VERIFY_MEDIA"] {
            self.values.insert(key.into(), "false".into());
        }
        self.values.insert("CHAT_IDS".into(), chat_id);
    }

    pub(crate) fn load_defaults(&mut self, err: &mut dyn io::Write) -> io::Result<()> {
        let Source::Dotenv(start) = &self.source else {
            return Ok(());
        };
        let start = start.clone();
        self.discover(start, err)
    }

    fn discover(&mut self, start: PathBuf, err: &mut dyn io::Write) -> io::Result<()> {
        if ta_config::dotenv_disabled(self.get("PYTHON_DOTENV_DISABLED").unwrap_or_default()) {
            return Ok(());
        }
        for dir in fs::canonicalize(start)?.ancestors() {
            let path = dir.join(".env");
            match fs::metadata(&path) {
                Ok(m) if m.is_file() => return self.load_file(&path, err),
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // Config::from_map cannot discover dotenv. Use this same merged snapshot
    // for Config, migration and the database handlers. Interpolate only
    // ${NAME} forms, with CLI/process values (including empty) taking priority.
    fn load_file(&mut self, path: &Path, err: &mut dyn io::Write) -> io::Result<()> {
        static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                // Group 3 is the assignment delimiter, so a bare key with an
                // `=` in its comment stays bare. As in python-dotenv, the
                // padding after `=` is consumed in full; an unquoted value
                // never starts with whitespace or a quote.
                r#"(?x)^ (?:export[\t\ ]+)? (?:'([^']+)'|([^'=\#\s][^=\#\s]*)) [\t\ ]*
            (?:(=) [\s&&[^\n]]* (?: '((?:\\.|[^'\\])*)' | "((?:\\.|[^"\\])*)" | ([^'"\s][^\n]*)? ))?
            [\t\ ]* (?:\#[^\n]*)? (?:\n|$)"#,
            )
            .unwrap()
        });
        static VAR: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\$\{([^}:]*)(?::-([^}]*))?\}").unwrap());
        let text = fs::read_to_string(path)?
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let mut lines = text.trim_start_matches('\u{feff}').trim_start();
        let mut file = BTreeMap::new();
        while !lines.is_empty() {
            let Some(m) = ENTRY.captures(lines) else {
                if !lines.starts_with('#') {
                    writeln!(err, "Ignored malformed .env entry")?;
                }
                lines = lines
                    .split_once('\n')
                    .map_or("", |(_, tail)| tail.trim_start());
                continue;
            };
            lines = lines[m[0].len()..].trim_start();
            let name = m.get(1).or_else(|| m.get(2)).unwrap().as_str();
            let value = if let Some(v) = m.get(4) {
                unescape(v.as_str(), false)
            } else if let Some(v) = m.get(5) {
                unescape(v.as_str(), true)
            } else if let Some(v) = m.get(6) {
                let raw = v.as_str();
                let end = raw
                    .match_indices('#')
                    .find(|(i, _)| m[0][..v.start() + *i].ends_with(char::is_whitespace))
                    .map_or(raw.len(), |(i, _)| i);
                raw[..end].trim().to_owned()
            } else if m.get(3).is_some() {
                String::new()
            } else {
                file.remove(name);
                continue;
            };
            let expanded = VAR.replace_all(&value, |m: &Captures<'_>| {
                self.values
                    .get(&m[1])
                    .or_else(|| file.get(&m[1]))
                    .cloned()
                    .unwrap_or_else(|| m.get(2).map_or("", |v| v.as_str()).to_owned())
            });
            file.insert(name.to_string(), expanded.into_owned());
        }
        for (name, value) in file {
            // Only the launcher can opt into automatic schema changes.
            if name != "TA_CONTAINER_MIGRATE" {
                self.values.entry(name).or_insert(value);
            }
        }
        Ok(())
    }
}

fn unescape(value: &str, double: bool) -> String {
    let mut chars = value.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(escaped) = chars.next() else { break };
        let decoded = match (double, escaped) {
            (_, '\\' | '\'') | (true, '"') => escaped,
            (true, 'a') => '\x07',
            (true, 'b') => '\x08',
            (true, 'f') => '\x0c',
            (true, 'n') => '\n',
            (true, 'r') => '\r',
            (true, 't') => '\t',
            (true, 'v') => '\x0b',
            _ => {
                out.push('\\');
                escaped
            }
        };
        out.push(decoded);
    }
    out
}

/// The archive and session folders that `--data-dir <path>` selects, as
/// plain absolute paths. Existing parts resolve through their links; the
/// rest stay as written. Nothing is created.
pub fn data_dir_paths(path: &str) -> io::Result<(PathBuf, PathBuf)> {
    let mut root = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        if part == Component::ParentDir {
            root.pop();
        } else {
            root.push(part);
            match fs::canonicalize(&root) {
                Ok(existing) => root = existing,
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
        }
    }
    let root = plain(root);
    Ok((root.join("backups"), root.join("session")))
}

/// `fs::canonicalize` on Windows returns a verbatim path (`\\?\C:\…`). In that
/// form Windows no longer reads `/` as a separator, so a value joined with `/`
/// later, such as `${BACKUP_PATH}/custom.db` in a dotenv file, names no file.
/// 9.14.2's `Path.resolve()` gives the plain form; keep that where it names
/// the same path.
fn plain(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(plain) = path.to_str().and_then(without_verbatim) {
        return PathBuf::from(plain);
    }
    path
}

/// The longest fixed path the archive derives from its root: the default
/// database's SQLite rollback journal.
const LONGEST_DERIVED: &str = r"\backups\telegram_backup.db-journal";

/// The plain form of a verbatim disk (`\\?\C:\…`) or network
/// (`\\?\UNC\server\share\…`) path. None when Windows would read the plain
/// form as another path: too long, or a component it rewrites or rejects.
#[cfg_attr(not(windows), allow(dead_code))]
fn without_verbatim(path: &str) -> Option<String> {
    let (plain, body) = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        let mut parts = rest.split('\\');
        // A network path needs its server and share.
        if parts.next()?.is_empty() || parts.next()?.is_empty() {
            return None;
        }
        (format!(r"\\{rest}"), rest)
    } else {
        let rest = path.strip_prefix(r"\\?\")?;
        let drive = rest.as_bytes();
        if drive.len() < 3 || !drive[0].is_ascii_alphabetic() || &drive[1..3] != b":\\" {
            return None;
        }
        (rest.to_owned(), &rest[3..])
    };
    // Windows refuses a plain path of MAX_PATH (260) UTF-16 units or more.
    // The archive's own files sit below the root, so the root keeps room for
    // the longest of them.
    if plain.encode_utf16().count() + LONGEST_DERIVED.len() >= 260 {
        return None;
    }
    let reserved = |part: &str| {
        let stem = part.split('.').next().unwrap_or_default().trim_end();
        let upper = stem.to_ascii_uppercase();
        matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit())
    };
    let readable = |part: &str| {
        !part.is_empty()
            && !part.ends_with(['.', ' '])
            && !part.contains(|c: char| c < ' ' || r#"<>:"/|?*"#.contains(c))
            && !reserved(part)
    };
    // The drive root (`C:\`) has no components.
    (body.is_empty() || body.split('\\').all(readable)).then_some(plain)
}

#[cfg(test)]
mod tests {
    use super::without_verbatim;

    #[test]
    fn a_verbatim_disk_path_becomes_plain() {
        let plain = |p: &str| without_verbatim(p);
        assert_eq!(
            plain(r"\\?\C:\Users\me\data").as_deref(),
            Some(r"C:\Users\me\data")
        );
        assert_eq!(plain(r"\\?\d:\").as_deref(), Some(r"d:\"));
        assert_eq!(
            plain(r"\\?\C:\Users\me\my data.v2").as_deref(),
            Some(r"C:\Users\me\my data.v2")
        );
    }

    #[test]
    fn a_network_data_dir_keeps_its_server_and_share() {
        assert_eq!(
            without_verbatim(r"\\?\UNC\nas\archive\data").as_deref(),
            Some(r"\\nas\archive\data")
        );
        assert_eq!(
            without_verbatim(r"\\?\UNC\nas\archive").as_deref(),
            Some(r"\\nas\archive")
        );
        assert_eq!(without_verbatim(r"\\?\UNC\nas"), None);
        assert_eq!(without_verbatim(r"\\?\UNC\\archive"), None);
    }

    #[test]
    fn a_path_the_plain_form_would_change_stays_verbatim() {
        for path in [
            r"C:\already\plain",
            r"\\?\Volume{0f3d7c2e-1b2a-4c5d-8e9f-001122334455}\data",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\data",
            r"\\?\C:\data\trailing.",
            r"\\?\C:\data\trailing ",
            r"\\?\C:\data\CON",
            r"\\?\C:\data\nul.txt",
            r"\\?\C:\data\com1",
            r"\\?\C:\data\a?b",
            r"\\?\C:\data\\double",
        ] {
            assert_eq!(without_verbatim(path), None, "{path}");
        }
        let long = format!(r"\\?\C:\{}", "a".repeat(260));
        assert_eq!(without_verbatim(&long), None);
    }

    #[test]
    fn a_plain_root_leaves_room_for_the_database_journal() {
        // 3 units for `C:\`, so 221 more make a root of 224 units.
        let fits = format!(r"C:\{}", "a".repeat(221));
        let full = format!(r"C:\{}", "a".repeat(222));
        assert_eq!(fits.encode_utf16().count(), 224);
        assert_eq!(fits.len() + super::LONGEST_DERIVED.len(), 259);
        assert_eq!(
            without_verbatim(&format!(r"\\?\{fits}")).as_deref(),
            Some(fits.as_str())
        );
        assert_eq!(without_verbatim(&format!(r"\\?\{full}")), None);
    }

    #[test]
    fn the_length_limit_counts_utf16_units_not_bytes() {
        // 89 UTF-16 units, but 261 UTF-8 bytes.
        let plain = format!(r"C:\{}", "中".repeat(86));
        assert_eq!(plain.encode_utf16().count(), 89);
        assert_eq!(plain.len(), 261);
        assert_eq!(
            without_verbatim(&format!(r"\\?\{plain}")).as_deref(),
            Some(plain.as_str())
        );
    }
}
