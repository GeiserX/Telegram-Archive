// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve once at the process boundary. Commands can inspect a report
//! without creating storage, connecting to a service or changing environ.
pub mod commands;
pub mod registry;
#[cfg(test)]
mod tests;
mod validation;

fn setting(key: &str) -> Option<registry::Setting> {
    registry::lookup(match key {
        "INCLUDE_CHAT_IDS" => "GLOBAL_INCLUDE_CHAT_IDS",
        "EXCLUDE_CHAT_IDS" => "GLOBAL_EXCLUDE_CHAT_IDS",
        "INCLUDE_FOLDER_IDS" => "GLOBAL_INCLUDE_FOLDER_IDS",
        "DATABASE_PATH" | "DATABASE_DIR" => "DB_PATH",
        _ => key,
    })
}

use crate::{Config, env::Env};
use std::{collections::BTreeMap, fs, io::Read, path::Path, sync::OnceLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Backup,
    Viewer,
}

type Values = BTreeMap<String, String>;

// Deliberately no Debug or Serialize. Only commands can render effective values.
pub struct Report {
    pub role: Role,
    pub values: Values,
    pub sources: Values,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub rollback: Vec<String>,
    /// Settings whose value came from a NAME_FILE input, after renames.
    pub(crate) from_file: std::collections::BTreeSet<String>,
}

pub struct Loaded {
    pub report: Report,
    config: Option<Config>,
    controls: Values,
    // Retain only enough to render the other role's migration lines. Never
    // open that role's files or expose these values to running services.
    migration: Values,
    // Transport names read from the settings file, with that source. The
    // report drops sources without a value, so keep them for migrate.
    transport_files: Values,
    // For database_warnings: what the settings file search reported, and the
    // database settings as loaded, with the content of each NAME_FILE input.
    discovery: Vec<String>,
    database: Values,
}

static STARTUP: OnceLock<Loaded> = OnceLock::new();

pub(crate) fn startup() -> Option<&'static Loaded> {
    STARTUP.get()
}

impl Loaded {
    pub fn effective(&self) -> impl Iterator<Item = (&String, &String)> {
        self.report.values.iter().chain(self.controls.iter())
    }
    pub(crate) fn get(&self, key: &str) -> Option<&String> {
        self.controls
            .get(key)
            .or_else(|| self.report.values.get(key))
    }
    pub fn migration_report(mut self) -> Report {
        // Check viewer settings only when generating both files. Backup
        // startup must never depend on the viewer's credentials or mounts.
        let mut viewer = Report {
            role: Role::Viewer,
            values: Values::new(),
            sources: Values::new(),
            warnings: vec![],
            errors: vec![],
            rollback: vec![],
            from_file: Default::default(),
        };
        // Transport settings from the settings file are not part of the
        // report. Name them so the operator copies them; never print them.
        for (key, source) in std::mem::take(&mut self.transport_files) {
            self.report.values.insert(key.clone(), String::new());
            self.report.sources.insert(key, source);
        }
        if let Some(selection) = self.migration.remove("CHAT_TYPES") {
            // The typed parser uses the empty 9.x spelling internally.
            self.report.values.insert("CHAT_TYPES".into(), selection);
        }
        for (key, value) in &self.migration {
            if let Some(name) = key.strip_suffix("_FILE") {
                if !value.is_empty() {
                    if !setting(name).is_some_and(|spec| spec.file) {
                        self.report
                            .errors
                            .push(format!("{key} is unsupported. Set {name} directly."));
                    } else if self.migration.get(name).is_some_and(|v| !v.is_empty()) {
                        self.report
                            .errors
                            .push(format!("{name} and {key} are both set. Choose one."));
                    } else {
                        viewer.values.insert(name.to_string(), String::new());
                        self.report.sources.insert(name.to_string(), key.clone());
                    }
                }
            } else {
                viewer.values.insert(key.clone(), value.clone());
            }
        }
        viewer.individual();
        // The typed parser also checks what the per-name checks cannot, such as
        // chat ids. Report each name once, and keep going after an error.
        let mut checking = Env(viewer.values.clone());
        while let Err(crate::ConfigError::Invalid { name, reason }) =
            crate::viewer::ViewerConfig::parse(&checking, &mut vec![])
        {
            if checking.0.remove(&name).is_none() {
                break;
            }
            let named = |e: &String| {
                e.strip_prefix(name.as_str())
                    .is_some_and(|rest| rest.starts_with([':', '=', ' ']))
            };
            if !viewer.errors.iter().any(named) {
                viewer.errors.push(format!("{name}: {reason}."));
            }
        }
        // The parser's own fallbacks, such as an unknown time zone, are
        // warnings that only it reports.
        let mut fallbacks = vec![];
        let _ = crate::viewer::ViewerConfig::parse(&checking, &mut fallbacks);
        for warning in fallbacks {
            if !viewer.warnings.iter().any(|w| w == warning) {
                viewer.warnings.push(warning.to_owned());
            }
        }
        self.report.errors.extend(viewer.errors);
        self.report.warnings.extend(viewer.warnings);
        self.report.values.extend(viewer.values);
        self.report
    }
    /// The warnings for a command that uses only the database, as if the
    /// settings had been loaded for it.
    pub fn database_warnings(&self) -> Vec<String> {
        let database = Self::from_values(self.report.role, self.database.clone(), true);
        let mut warnings = self.discovery.clone();
        warnings.extend(database.report.warnings);
        warnings
    }
    pub fn config(&self) -> Option<&Config> {
        self.config.as_ref()
    }
    /// For `config check` only. 9.x parses SCHEDULE only in the scheduler and
    /// in status, so other commands start with an invalid value.
    /// It reads the resolved value, so an invalid account does not hide it.
    pub fn schedule_error(&self) -> Option<String> {
        let schedule = self
            .report
            .values
            .get("SCHEDULE")
            .filter(|v| !v.is_empty())?;
        crate::cron::Fields::parse(schedule)
            .err()
            .map(|e| format!("SCHEDULE: {e}."))
    }
    /// The viewer owns one immutable snapshot, shared across worker threads.
    pub fn install(mut self) -> Result<&'static Self, &'static str> {
        if self.config.is_none() {
            return Err("Invalid configuration");
        }
        self.migration.clear();
        STARTUP
            .set(self)
            .map_err(|_| "Configuration was already loaded")?;
        Ok(STARTUP.get().unwrap())
    }

    pub fn from_process(role: Role, file: Option<&Path>) -> Self {
        Self::process(role, file, Self::in_container())
    }

    fn in_container() -> bool {
        std::env::var_os("TA_CONTAINER_MIGRATE").is_some()
            || std::env::var_os("TA_CONTAINER").is_some()
            || Path::new("/.dockerenv").exists()
            || Path::new("/run/.containerenv").exists()
    }

    pub fn process(role: Role, file: Option<&Path>, container: bool) -> Self {
        Self::read(role, Self::variables(), file, container)
    }

    /// Explicit schema maintenance does not need backup or delivery credentials.
    pub fn database_only(file: Option<&Path>) -> Self {
        Self::resolve(
            Role::Backup,
            Self::variables(),
            file,
            Self::in_container(),
            true,
        )
    }

    /// Values an argument selects, such as the folders of `--data-dir`, win
    /// over the process and the .env file. 9.x wrote them into the process
    /// environment before it loaded the file.
    pub fn from_arguments(
        role: Role,
        file: Option<&Path>,
        arguments: impl IntoIterator<Item = (String, String)>,
        database_only: bool,
    ) -> Self {
        let mut vars = Self::variables();
        vars.extend(arguments);
        Self::resolve(role, vars, file, Self::in_container(), database_only)
    }

    fn variables() -> Values {
        std::env::vars_os()
            .filter_map(|(name, value)| {
                Some((
                    name.into_string().ok()?,
                    value.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }

    pub fn read(role: Role, vars: Values, file: Option<&Path>, container: bool) -> Self {
        Self::resolve(role, vars, file, container, false)
    }

    /// Validate exactly these settings, without looking for a settings file.
    pub fn from_values(role: Role, vars: Values, database_only: bool) -> Self {
        // Discovery is what a container skips; nothing else depends on it.
        Self::resolve(role, vars, None, true, database_only)
    }

    fn resolve(
        role: Role,
        vars: Values,
        file: Option<&Path>,
        container: bool,
        database_only: bool,
    ) -> Self {
        let mut report = Report {
            role,
            values: Values::new(),
            sources: Values::new(),
            warnings: vec![],
            errors: vec![],
            rollback: vec![],
            from_file: Default::default(),
        };
        let mut input = Self::inputs(vars, file, container, &mut report);
        let discovery = report.warnings.clone();
        // Private launcher controls come only from the process, never dotenv.
        let from_process = |key: &str| report.sources.get(key).is_some_and(|s| s == "environment");
        let mut controls = [
            "TA_CONTAINER_MIGRATE",
            "TA_CONTAINER",
            "VIEWER_WEB_DIR",
            "PARITY_EPOCH",
        ]
        .into_iter()
        .filter(|key| from_process(key))
        .filter_map(|name| input.remove(name).map(|v| (name.to_owned(), v)))
        .collect::<Values>();
        let mut transport_files = Values::new();
        // Transport settings also come from the selected .env. A process value
        // in either spelling hides the file's values for that variable.
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "SSL_CERT_FILE",
        ] {
            let lower = name.to_ascii_lowercase();
            let both = [name, lower.as_str()];
            let spellings = if name == "SSL_CERT_FILE" {
                &both[..1]
            } else {
                &both[..]
            };
            let process = spellings.iter().any(|key| from_process(key));
            for key in spellings {
                if let Some(value) = input.remove(*key)
                    && (from_process(key) || !process)
                {
                    if !from_process(key)
                        && let Some(source) = report.sources.get(*key)
                    {
                        transport_files.insert((*key).to_owned(), source.clone());
                    }
                    controls.insert((*key).to_owned(), value);
                }
            }
        }
        let is_database = |name: &str| {
            name == "BACKUP_PATH"
                || name.starts_with("DB_")
                || name.starts_with("DATABASE_")
                || name.starts_with("POSTGRES_")
        };
        let mut database = input.clone();
        database.retain(|name, _| is_database(name));
        if database_only {
            input = database.clone();
        }
        let mut migration: Values = input
            .iter()
            .filter_map(|(key, value)| {
                let name = key.strip_suffix("_FILE").unwrap_or(key);
                let spec = setting(name)?;
                if !spec.ignored && role == Role::Backup && spec.viewer_only {
                    let content = if spec.secret && !value.is_empty() {
                        "<set>"
                    } else {
                        value
                    };
                    Some((key.clone(), content.to_owned()))
                } else {
                    None
                }
            })
            .collect();
        if role == Role::Backup
            && input
                .get("CHAT_TYPES")
                // Compose replaces an empty CHAT_TYPES= with every type.
                .is_some_and(|s| s.trim().is_empty() || s.trim().eq_ignore_ascii_case("none"))
        {
            migration.insert("CHAT_TYPES".into(), "none".into());
        }
        report.resolve(input);
        // Keep what was read, never the path: a file can change or go away.
        database.retain(|key, _| setting(key).is_some() || !key.ends_with("_FILE"));
        for name in &report.from_file {
            if is_database(name)
                && let Some(value) = report.values.get(name)
            {
                database.insert(name.clone(), value.clone());
            }
        }
        report.translate();
        let config = report.validate();
        Self {
            report,
            config,
            controls,
            migration,
            transport_files,
            discovery,
            database,
        }
    }

    /// Resolve only heartbeat settings. A broken archive or a missing
    /// credential file must not make the liveness probe depend on storage.
    /// The arguments are the ones [Self::from_arguments] takes, so the probe
    /// reads the heartbeat path the scheduler writes.
    pub fn heartbeat(
        file: Option<&Path>,
        arguments: impl IntoIterator<Item = (String, String)>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut vars = Self::variables();
        vars.extend(arguments);
        Self::heartbeat_from(vars, file, Self::in_container())
    }

    fn heartbeat_from(
        vars: Values,
        file: Option<&Path>,
        container: bool,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut report = Report {
            role: Role::Backup,
            values: Values::new(),
            sources: Values::new(),
            warnings: vec![],
            errors: vec![],
            rollback: vec![],
            from_file: Default::default(),
        };
        let mut input = Self::inputs(vars, file, container, &mut report);
        if let Some(error) = report.errors.into_iter().next() {
            return Err(error);
        }
        input.retain(|k, _| matches!(k.as_str(), "HEARTBEAT_FILE" | "HEARTBEAT_MAX_AGE_SECONDS"));
        Ok(input)
    }

    fn inputs(vars: Values, file: Option<&Path>, container: bool, report: &mut Report) -> Values {
        let env = Env(vars);
        let mut input = Values::new();
        if !container && file.is_none() {
            let dirs = std::env::current_dir().into_iter().chain(
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_owned)),
            );
            if let Some(skipped) = legacy_dotenv(dirs, Path::new(".env")) {
                report.warnings.push(format!("Skipped a 9.x checkout file at {}. Use --env-file PATH before the command to select it.",skipped.display()));
            } else if !Path::new(".env").exists() && upgrade_hint(&env.0) {
                report.warnings.push("No local .env found. For a native 9.x upgrade, select the checkout file with --env-file PATH.".to_owned());
            }
        }
        if file.is_some() || !container {
            let path = file.unwrap_or(Path::new(".env"));
            match fs::read_to_string(path) {
                Ok(contents) => {
                    let (defaults, warnings) = env.dotenv(&contents);
                    input = defaults.0;
                    report
                        .warnings
                        .extend(warnings.into_iter().map(str::to_owned));
                }
                Err(e) if file.is_none() && e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => report.errors.push(format!(
                    "Cannot read settings from {} ({})",
                    path.display(),
                    e.kind()
                )),
            }
        }
        let source = if file.is_some() { "--env-file" } else { ".env" };
        for key in input.keys() {
            report.sources.insert(key.clone(), source.to_owned());
        }
        for (key, value) in env.0 {
            report.sources.insert(key.clone(), "environment".into());
            input.insert(key, value);
        }
        input
    }
}

// Without a local .env, point at --env-file only when the environment does
// not already configure the archive in v10 names.
fn upgrade_hint(vars: &Values) -> bool {
    let names = || vars.keys().map(|k| k.strip_suffix("_FILE").unwrap_or(k));
    names().any(|k| registry::lookup(k).is_none() && setting(k).is_some())
        || !names().any(|k| registry::lookup(k).is_some_and(|s| !s.ignored))
}

// Look for the old checkout, never read a second file implicitly.
fn legacy_dotenv(
    dirs: impl Iterator<Item = std::path::PathBuf>,
    chosen: &Path,
) -> Option<std::path::PathBuf> {
    let selected = chosen.canonicalize().ok();
    for dir in dirs {
        for root in dir.ancestors() {
            if root.join("telegram_archive/config.py").is_file()
                && root.join("pyproject.toml").is_file()
            {
                let candidate = root.join(".env");
                if candidate.is_file() && candidate.canonicalize().ok() != selected {
                    return Some(candidate);
                }
                break;
            }
        }
    }
    None
}

fn file_input(path: &Path, list: bool) -> Result<String, String> {
    const MAX: u64 = 1024 * 1024;
    if !path.is_absolute() {
        return Err("use an absolute path".into());
    }
    let problem = |e: std::io::Error| format!("cannot read the file ({})", e.kind());
    if !fs::metadata(path).map_err(problem)?.is_file() {
        return Err("expected a regular file".into());
    }
    let mut bytes = vec![];
    fs::File::open(path)
        .map_err(problem)?
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(problem)?;
    if bytes.len() as u64 > MAX {
        return Err("file exceeds 1 MiB".into());
    }
    let mut value = String::from_utf8(bytes).map_err(|_| "expected UTF-8 text")?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    if value.contains('\0') {
        return Err("file contains a NUL character".into());
    }
    if list && value.split([',', '\r', '\n']).all(|s| s.trim().is_empty()) {
        return Err("empty list file, supply at least one ID".into());
    }
    Ok(value)
}

impl Report {
    fn resolve(&mut self, input: Values) {
        for (key, value) in &input {
            // HEARTBEAT_FILE is a setting in its own right.
            let direct = setting(key);
            let name = if direct.is_some() {
                key.as_str()
            } else {
                key.strip_suffix("_FILE").unwrap_or(key)
            };
            let file = name != key;
            let Some(setting) = direct.or_else(|| setting(name)) else {
                if key.starts_with("TG_ACCOUNT_") && self.role == Role::Backup {
                    self.errors
                        .push(format!("{key} is not a recognized account setting"));
                } else {
                    self.unknown(key);
                }
                continue;
            };
            if setting.ignored {
                self.warnings
                    .push(format!("{key} is ignored in v10. Remove it."));
                continue;
            }
            if self.role == Role::Viewer && setting.backup_only {
                if setting.secret && !value.is_empty() {
                    self.warnings.push(format!(
                        "{key} reached the viewer. Put it in the backup environment only."
                    ));
                }
                continue;
            }
            if self.role == Role::Backup && setting.viewer_only {
                continue;
            }
            if file {
                if value.is_empty() {
                    continue;
                }
                if !setting.file {
                    self.errors
                        .push(format!("{key} is unsupported. Set {name} directly."));
                    continue;
                }
                if input.get(name).is_some_and(|v| !v.is_empty()) {
                    self.errors
                        .push(format!("{name} and {key} are both set. Choose one."));
                    continue;
                }
                self.rollback.push(format!(
                    "9.x cannot load {key}. Supply {name} before rollback."
                ));
                let path = Path::new(value);
                match file_input(path, setting.list) {
                    Ok(contents) => {
                        self.values.insert(name.into(), contents);
                        self.sources.insert(name.into(), key.clone());
                        self.from_file.insert(name.into());
                    }
                    Err(error) => self
                        .errors
                        .push(format!("{key} ({}): {error}", path.display())),
                }
            } else {
                self.values.insert(key.clone(), value.clone());
            }
        }
        self.sources.retain(|k, _| self.values.contains_key(k));
    }

    fn translate(&mut self) {
        // Iterate database aliases from lowest to highest priority.
        for (old, new) in [
            ("INCLUDE_CHAT_IDS", "GLOBAL_INCLUDE_CHAT_IDS"),
            ("EXCLUDE_CHAT_IDS", "GLOBAL_EXCLUDE_CHAT_IDS"),
            ("INCLUDE_FOLDER_IDS", "GLOBAL_INCLUDE_FOLDER_IDS"),
            ("DATABASE_DIR", "DB_PATH"),
            ("DATABASE_PATH", "DB_PATH"),
        ] {
            let Some(mut value) = self.values.remove(old) else {
                continue;
            };
            let source = self.sources.remove(old).unwrap_or_default();
            let file = self.from_file.remove(old);
            let db = new == "DB_PATH";
            if (db && value.is_empty())
                || (!db && self.values.get(new).is_some_and(|v| !v.is_empty()))
            {
                self.warnings
                    .push(format!("Ignoring {old}. Use {new} in v10."));
                continue;
            }
            if old == "DATABASE_DIR" {
                value = Path::new(&value)
                    .join("telegram_backup.db")
                    .to_string_lossy()
                    .into_owned();
            }
            self.values.insert(new.into(), value);
            if file {
                self.from_file.insert(new.into());
            }
            self.sources
                .insert(new.into(), format!("{old} (renamed, {source})"));
            self.warnings.push(format!(
                "Translated {old} to {new}. Update the name before v11."
            ));
        }
    }
}
