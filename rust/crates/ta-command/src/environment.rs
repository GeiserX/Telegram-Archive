//! A process-local view for handlers, including those that need database
//! settings outside Config. No mutation of the process environment.
use regex::{Captures, Regex};
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

#[derive(Default)]
pub struct Environment {
    values: BTreeMap<String, String>,
    discover_from: Option<PathBuf>,
}

impl Environment {
    /// Use the process environment and defer dotenv discovery until startup.
    pub fn process() -> Self {
        Self::from_map(
            env::vars_os().filter_map(|(k, v)| {
                Some((k.into_string().ok()?, v.to_string_lossy().into_owned()))
            }),
        )
        .with_dotenv_from(".")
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
            discover_from: None,
        }
    }

    pub fn with_dotenv_from(mut self, directory: impl Into<PathBuf>) -> Self {
        self.discover_from = Some(directory.into());
        self
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn values(&self) -> &BTreeMap<String, String> {
        &self.values
    }

    pub(crate) fn data_dir(&mut self, path: &str) -> io::Result<()> {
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
        let backup = root.join("backups");
        let session = root.join("session");
        self.values
            .insert("BACKUP_PATH".into(), backup.to_string_lossy().into_owned());
        self.values
            .insert("SESSION_DIR".into(), session.to_string_lossy().into_owned());
        fs::create_dir_all(backup)?;
        fs::create_dir_all(session)
    }

    pub(crate) fn topics(&mut self, chat_id: String) {
        for key in ["DOWNLOAD_MEDIA", "SYNC_DELETIONS_EDITS", "VERIFY_MEDIA"] {
            self.values.insert(key.into(), "false".into());
        }
        self.values.insert("CHAT_IDS".into(), chat_id);
    }

    pub(crate) fn load_defaults(&mut self, err: &mut dyn io::Write) -> io::Result<()> {
        let Some(start) = self.discover_from.take() else {
            return Ok(());
        };
        if matches!(
            self.get("PYTHON_DOTENV_DISABLED")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "t" | "yes" | "y"
        ) {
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
                r#"(?x)^ (?:export[\t\ ]+)? (?:'([^']+)'|([^'=\#\s][^=\#\s]*)) [\t\ ]*
            (?:= [\t\ ]* (?: '((?:\\.|[^'\\])*)' | "((?:\\.|[^"\\])*)" | ([^'"\n][^\n]*)? ))?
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
            let value = if let Some(v) = m.get(3) {
                unescape(v.as_str(), false)
            } else if let Some(v) = m.get(4) {
                unescape(v.as_str(), true)
            } else if let Some(v) = m.get(5) {
                let raw = v.as_str();
                let end = raw
                    .match_indices('#')
                    .find(|(i, _)| m[0][..v.start() + *i].ends_with(char::is_whitespace))
                    .map_or(raw.len(), |(i, _)| i);
                raw[..end].trim().to_owned()
            } else if m[0].contains('=') {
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
            self.values.entry(name).or_insert(value);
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
