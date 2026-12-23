//! `archive-tg config check|show|migrate|docs`.
//!
//! These commands read only the [`Report`] the loader already built and the
//! static settings registry. They never read the environment, a file or the
//! database, and they change nothing on disk. No secret value, no phone
//! number in full and no content of a `NAME_FILE` is ever printed: secrets
//! show `<set>`, lists show a count, and `config migrate` writes a commented
//! placeholder where the user must copy a value by hand.

use std::fmt::Write as _;
use std::io::Write;

use super::registry::{self, Setting};
use super::{Report, Role};

/// The configuration is valid (warnings allowed unless `--strict`).
pub const EXIT_OK: i32 = 0;
/// The configuration has errors, or warnings under `--strict`.
pub const EXIT_INVALID: i32 = 1;
/// The command line is wrong.
pub const EXIT_USAGE: i32 = 2;
/// Standard output could not be written (sysexits `EX_IOERR`).
pub const EXIT_IO: i32 = 74;

const USAGE: &str = "\
usage: archive-tg config <command>

commands:
  check [--strict] [--for 9]   validate the settings of this container's role
  show [--all] [--json]        print the effective settings and their sources
  migrate                      print a cleaned .env and telegram.env to paste
  docs                         print the environment variable reference

check exits 0 when valid (warnings included), 1 on errors, 2 on a usage mistake.
--strict turns warnings into errors. --for 9 also lists settings that 9.14.2
and later 9.x would not read, so a rollback would lose them.
";

/// The registry functions the commands use. Tests swap in a synthetic table.
struct Registry {
    lookup: fn(&str) -> Option<Setting>,
    settings: fn() -> Vec<Setting>,
    docs: fn() -> String,
}

fn all_settings() -> Vec<Setting> {
    registry::settings().collect()
}

const REGISTRY: Registry = Registry {
    lookup: registry::lookup,
    settings: all_settings,
    docs: registry::docs,
};

/// Run `config <args>`. `args` are the words after `config`.
pub fn run(
    args: &[String],
    report: &Report,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    run_with(&REGISTRY, args, report, stdout, stderr)
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Check { strict: bool, for9: bool },
    Show { all: bool, json: bool },
    Migrate,
    Docs,
    Help,
}

/// What a command prints, built in full before anything is written.
struct Output {
    stdout: String,
    stderr: String,
    code: i32,
}

fn run_with(
    reg: &Registry,
    args: &[String],
    report: &Report,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let out = match parse(args) {
        Ok(Command::Help) => Output {
            stdout: USAGE.to_owned(),
            stderr: String::new(),
            code: EXIT_OK,
        },
        Ok(Command::Check { strict, for9 }) => check(report, strict, for9),
        Ok(Command::Show { all, json }) => show(reg, report, all, json),
        Ok(Command::Migrate) => migrate(reg, report),
        Ok(Command::Docs) => Output {
            stdout: (reg.docs)(),
            stderr: String::new(),
            code: EXIT_OK,
        },
        Err(message) => Output {
            stdout: String::new(),
            stderr: format!("error: {message}\n\n{USAGE}"),
            code: EXIT_USAGE,
        },
    };
    emit(out, stdout, stderr)
}

fn emit(out: Output, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    if let Err(error) = stdout
        .write_all(out.stdout.as_bytes())
        .and_then(|()| stdout.flush())
    {
        // Best effort: stderr may be broken too, and the exit code still says so.
        let _ = writeln!(stderr, "error: cannot write standard output: {error}");
        return EXIT_IO;
    }
    // The result is out. A closed stderr loses the warnings and nothing else.
    let _ = stderr
        .write_all(out.stderr.as_bytes())
        .and_then(|()| stderr.flush());
    out.code
}

fn parse(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Command::Help);
    }
    let Some((name, rest)) = args.split_first() else {
        return Err("config needs a command: check, show, migrate or docs".to_owned());
    };
    match name.as_str() {
        "help" => no_args("help", rest).map(|()| Command::Help),
        "check" => {
            let (mut strict, mut for9) = (false, false);
            let mut words = rest.iter();
            while let Some(word) = words.next() {
                match word.as_str() {
                    "--strict" => strict = true,
                    "--for" => match words.next() {
                        Some(version) => for9 |= for_version(version)?,
                        None => return Err("config check: --for needs a version: 9".to_owned()),
                    },
                    other => match other.strip_prefix("--for=") {
                        Some(version) => for9 |= for_version(version)?,
                        None => return Err(unknown("check", other)),
                    },
                }
            }
            Ok(Command::Check { strict, for9 })
        }
        "show" => {
            let (mut all, mut json) = (false, false);
            for word in rest {
                match word.as_str() {
                    "--all" => all = true,
                    "--json" => json = true,
                    other => return Err(unknown("show", other)),
                }
            }
            Ok(Command::Show { all, json })
        }
        "migrate" => no_args("migrate", rest).map(|()| Command::Migrate),
        "docs" => no_args("docs", rest).map(|()| Command::Docs),
        other => Err(format!(
            "config has no command {other:?}; use check, show, migrate or docs"
        )),
    }
}

fn for_version(version: &str) -> Result<bool, String> {
    if version == "9" {
        Ok(true)
    } else {
        Err(format!(
            "config check: --for accepts only 9 (rollback to 9.14.2 or later 9.x, including 9.15.x), not {version:?}"
        ))
    }
}

fn no_args(command: &str, rest: &[String]) -> Result<(), String> {
    match rest.first() {
        None => Ok(()),
        Some(word) => Err(unknown(command, word)),
    }
}

fn unknown(command: &str, word: &str) -> String {
    format!("config {command}: unknown argument {word:?}")
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Backup => "backup",
        Role::Viewer => "viewer",
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

// ---------------------------------------------------------------- check

fn check(report: &Report, strict: bool, for9: bool) -> Output {
    let mut out = String::new();
    for notice in &report.notices {
        let _ = writeln!(out, "notice: {notice}");
    }
    for error in &report.errors {
        let _ = writeln!(out, "error: {error}");
    }
    for warning in &report.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    let mut warnings = report.warnings.len();
    if for9 {
        if report.rollback.is_empty() {
            out.push_str(
                "rollback: 9.14.2 and later 9.x (including 9.15.x) read every setting here\n",
            );
        } else {
            for item in &report.rollback {
                let _ = writeln!(out, "rollback: {item}");
            }
            warnings += report.rollback.len();
        }
    }
    let errors = report.errors.len();
    let failed = errors > 0 || (strict && warnings > 0);
    let counts = format!(
        "{}, {}",
        plural(errors, "error", "errors"),
        plural(warnings, "warning", "warnings")
    );
    let role = role_name(report.role);
    let verdict = if errors > 0 {
        "invalid"
    } else if failed {
        "invalid under --strict"
    } else {
        "valid"
    };
    let _ = writeln!(out, "config check ({role}): {verdict} ({counts})");
    if failed {
        // Repeat the same check: the role and flags decide what it reports.
        let viewer = if report.role == Role::Viewer {
            "viewer "
        } else {
            ""
        };
        let strict = if strict { " --strict" } else { "" };
        let for9 = if for9 { " --for 9" } else { "" };
        let tail = if report.container {
            ", then go on with the next step of your install or upgrade. In an upgrade, the backup starts first and the viewer after it."
        } else {
            "."
        };
        let _ = writeln!(
            out,
            "Fix each setting above where it is set, run `archive-tg {viewer}config check{strict}{for9}` again with the same `--env-file PATH` if you gave one{tail}"
        );
    }
    Output {
        stdout: out,
        stderr: String::new(),
        code: if failed { EXIT_INVALID } else { EXIT_OK },
    }
}

// ---------------------------------------------------------------- show

/// How one value may be shown, decided once for show and migrate alike.
#[derive(Debug, PartialEq, Eq)]
enum Shown {
    /// Safe to print as is.
    Plain(String),
    /// A secret, or a value that came from a file: print `<set>` only.
    Hidden,
    /// A list: print the count only.
    Count(usize),
    /// A phone number: print the masked form only.
    Phone(String),
    /// A URL whose userinfo (`user:password@`) was stripped.
    RedactedUrl(String),
}

fn classify(setting: Option<&Setting>, name: &str, value: &str, source: &str) -> Shown {
    // A name the registry does not know is treated as a secret: fail safe.
    let Some(setting) = setting else {
        return Shown::Hidden;
    };
    if setting.secret {
        Shown::Hidden
    } else if setting.list {
        Shown::Count(list_entries(value).count())
    } else if from_file(name, source) {
        Shown::Hidden
    } else if is_phone(name) {
        Shown::Phone(mask_phone(value))
    } else if setting.url {
        if value.contains('@') {
            let http_scheme = value.trim().split_once("://").is_some_and(|(scheme, _)| {
                scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
            });
            if !http_scheme {
                Shown::Hidden
            } else if let Some(stripped) = strip_url_userinfo(value) {
                if stripped.contains('@') {
                    Shown::Hidden
                } else {
                    Shown::RedactedUrl(stripped)
                }
            } else {
                Shown::Hidden
            }
        } else {
            Shown::Plain(value.to_owned())
        }
    } else {
        Shown::Plain(value.to_owned())
    }
}

/// Strip any `userinfo@` part from a URL authority so credentials never appear
/// in `config show`, `config show --json`, or `config migrate`.
fn strip_url_userinfo(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let scheme_end = trimmed.find("://")?;
    let after_scheme = scheme_end + 3;
    let rest = &trimmed[after_scheme..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let at = authority.rfind('@')?;
    let mut out = String::with_capacity(trimmed.len() - (at + 1));
    out.push_str(&trimmed[..after_scheme]);
    out.push_str(&authority[at + 1..]);
    out.push_str(&rest[authority_end..]);
    Some(out)
}

/// The source names an exact `<NAME>_FILE` variable, so the value is file content.
fn from_file(name: &str, source: &str) -> bool {
    if source.strip_suffix("_FILE") == Some(name) {
        return true;
    }
    source
        .strip_suffix(')')
        .and_then(|s| s.split_once(" (renamed, "))
        .is_some_and(|(old, inner)| inner.strip_suffix("_FILE") == Some(old))
}

fn is_phone(name: &str) -> bool {
    name == "TELEGRAM_PHONE" || name.ends_with("_PHONE_NUMBER") || name.ends_with("_PHONE")
}

fn mask_phone(value: &str) -> String {
    // Mask the digits, not positions: separators such as `-` or spaces
    // would otherwise take the place of a hidden digit.
    // Only a leading `+` is kept: one inside the number is a separator.
    let value = value.trim();
    let chars: Vec<char> = value
        .strip_prefix('+')
        .map(|_| '+')
        .into_iter()
        .chain(value.chars().filter(char::is_ascii_digit))
        .collect();
    if chars.len() <= 6 {
        return "•".repeat(chars.len());
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 3..].iter().collect();
    format!("{head}{}{tail}", "•".repeat(chars.len() - 6))
}

fn list_entries(value: &str) -> impl Iterator<Item = &str> {
    value
        .split([',', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
}

fn count_label(name: &str, count: usize) -> String {
    if name.contains("_IDS") {
        plural(count, "id", "ids")
    } else {
        plural(count, "entry", "entries")
    }
}

fn applies(setting: &Setting, role: Role) -> bool {
    match role {
        Role::Backup => !setting.viewer_only,
        Role::Viewer => !setting.backup_only,
    }
}

fn is_template(name: &str) -> bool {
    name.contains('<')
}

fn is_empty_secret(name: &str, value: &str, source: &str, setting: Option<&Setting>) -> bool {
    setting.is_none_or(|s| s.secret)
        && value.is_empty()
        && !from_file(name, source)
        && !is_transport(name, setting)
}

fn equals_default(setting: Option<&Setting>, value: &str) -> bool {
    setting
        .and_then(|s| s.default)
        .is_some_and(|default| default == value)
}

struct Row {
    name: String,
    /// `None` when the setting has no value and no default.
    shown: Option<Shown>,
    source: String,
    default: bool,
}

fn rows(reg: &Registry, report: &Report, all: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    for (name, value) in &report.values {
        let setting = (reg.lookup)(name);
        if !all && equals_default(setting.as_ref(), value) {
            continue;
        }
        let mut source = report
            .sources
            .get(name)
            .cloned()
            .unwrap_or_else(|| "unknown".to_owned());
        let empty_secret = is_empty_secret(name, value, &source, setting.as_ref());
        if !all && empty_secret {
            continue;
        }
        if setting.as_ref().is_some_and(|s| s.ignored) {
            source.push_str(" (ignored)");
        }
        rows.push(Row {
            name: name.clone(),
            shown: (!empty_secret).then(|| classify(setting.as_ref(), name, value, &source)),
            source,
            default: false,
        });
    }
    if all {
        for setting in (reg.settings)() {
            if setting.ignored
                || is_template(setting.name)
                || !applies(&setting, report.role)
                || report.values.contains_key(setting.name)
            {
                continue;
            }
            let shown = setting.default.map(|default| {
                if setting.secret {
                    Shown::Hidden
                } else if setting.list {
                    Shown::Count(list_entries(default).count())
                } else {
                    Shown::Plain(default.to_owned())
                }
            });
            rows.push(Row {
                name: setting.name.to_owned(),
                shown,
                source: "default".to_owned(),
                default: true,
            });
        }
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

fn display(row: &Row) -> String {
    match &row.shown {
        None => "(unset)".to_owned(),
        Some(Shown::Hidden) if row.default => "<default>".to_owned(),
        Some(Shown::Hidden) => "<set>".to_owned(),
        Some(Shown::Count(count)) => count_label(&row.name, *count),
        Some(Shown::Phone(masked)) => masked.clone(),
        Some(Shown::RedactedUrl(stripped)) => single_line(stripped),
        Some(Shown::Plain(value)) => single_line(value),
    }
}

fn single_line(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
        .replace('\u{0085}', "\\u0085")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn show(reg: &Registry, report: &Report, all: bool, json: bool) -> Output {
    let valid = report.errors.is_empty();
    if json {
        return show_json(reg, report, all, valid);
    }
    let mut err = String::new();
    for notice in &report.notices {
        let _ = writeln!(err, "notice: {notice}");
    }
    for error in &report.errors {
        let _ = writeln!(err, "error: {error}");
    }
    for warning in &report.warnings {
        let _ = writeln!(err, "warning: {warning}");
    }
    if !valid {
        let _ = writeln!(
            err,
            "config show ({}): settings withheld until the {} above are fixed",
            role_name(report.role),
            plural(report.errors.len(), "error", "errors")
        );
        return Output {
            stdout: String::new(),
            stderr: err,
            code: EXIT_INVALID,
        };
    }
    let rows = rows(reg, report, all);
    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("Every setting holds its default value. `config show --all` lists them.\n");
    } else {
        let cells: Vec<(&str, String, &str)> = rows
            .iter()
            .map(|row| (row.name.as_str(), display(row), row.source.as_str()))
            .collect();
        let name_width = cells
            .iter()
            .map(|(name, _, _)| name.chars().count())
            .chain([7])
            .max()
            .unwrap_or(7);
        let value_width = cells
            .iter()
            .map(|(_, value, _)| value.chars().count())
            .chain([5])
            .max()
            .unwrap_or(5)
            .min(48);
        let mut line = |name: &str, value: &str, source: &str| {
            let text = format!("{name:<name_width$}  {value:<value_width$}  {source}");
            out.push_str(text.trim_end());
            out.push('\n');
        };
        line("SETTING", "VALUE", "SOURCE");
        for (name, value, source) in &cells {
            line(name, value, source);
        }
    }
    Output {
        stdout: out,
        stderr: err,
        code: EXIT_OK,
    }
}

fn show_json(reg: &Registry, report: &Report, all: bool, valid: bool) -> Output {
    use serde_json::{Map, Value, json};
    let mut root = Map::new();
    root.insert("role".into(), json!(role_name(report.role)));
    root.insert("valid".into(), json!(valid));
    if valid {
        let settings: Vec<Value> = rows(reg, report, all)
            .iter()
            .map(|row| {
                let mut entry = Map::new();
                entry.insert("name".into(), json!(row.name));
                let (value, redacted, count) = match &row.shown {
                    None => (Value::Null, false, None),
                    Some(Shown::Hidden) => (Value::Null, true, None),
                    Some(Shown::Count(count)) => (Value::Null, false, Some(*count)),
                    Some(Shown::Phone(masked)) => (json!(masked), true, None),
                    Some(Shown::RedactedUrl(stripped)) => (json!(stripped), true, None),
                    Some(Shown::Plain(value)) => (json!(value), false, None),
                };
                entry.insert("value".into(), value);
                entry.insert("redacted".into(), json!(redacted));
                if let Some(count) = count {
                    entry.insert("count".into(), json!(count));
                }
                entry.insert("source".into(), json!(row.source));
                entry.insert("default".into(), json!(row.default));
                Value::Object(entry)
            })
            .collect();
        root.insert("settings".into(), Value::Array(settings));
    }
    root.insert("warnings".into(), json!(report.warnings));
    root.insert("errors".into(), json!(report.errors));
    let mut text = serde_json::to_string_pretty(&Value::Object(root))
        .unwrap_or_else(|_| "{\"valid\":false}".to_owned());
    text.push('\n');
    let mut err = String::new();
    for notice in &report.notices {
        let _ = writeln!(err, "notice: {notice}");
    }
    Output {
        stdout: text,
        stderr: err,
        code: if valid { EXIT_OK } else { EXIT_INVALID },
    }
}

// ---------------------------------------------------------------- migrate

/// Telegram credentials and every other backup-only secret go to
/// `telegram.env`, which only the backup reads.
fn belongs_in_telegram_env(name: &str, setting: Option<&Setting>) -> bool {
    name.starts_with("TELEGRAM_")
        || name.starts_with("TG_ACCOUNT_")
        || setting.is_some_and(|s| s.secret && s.backup_only)
        || is_transport(name, setting)
}

/// A proxy or CA setting the backup's webhook client reads. A proxy URL can
/// carry credentials, so it belongs only to the backup.
fn is_transport(name: &str, setting: Option<&Setting>) -> bool {
    setting.is_none() && (name.to_ascii_uppercase().ends_with("_PROXY") || name == "SSL_CERT_FILE")
}

/// `TG_ACCOUNT_2_CHAT_TYPES` groups under `TG_ACCOUNT_2`; others under their first word.
fn group_of(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("TG_ACCOUNT_") {
        let number: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !number.is_empty() {
            return format!("TG_ACCOUNT_{number}");
        }
    }
    name.split('_').next().unwrap_or(name).to_owned()
}

/// One assignment that both Compose and the native reader read back as
/// `value`, or `None` when no such line exists and the value must be copied.
fn env_value(value: &str) -> Option<String> {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.,:/+@=*%~^[]{}()".contains(c));
    let quoted = if value.is_empty() || plain {
        value.to_owned()
    } else if !value.contains(['\'', '\n', '\r', '\\']) {
        // A backslash takes the double-quoted form below, where compose and
        // the dotenv reader both decode `\\` to one backslash.
        // Single quotes are literal in compose: no escapes, no interpolation.
        format!("'{value}'")
    } else {
        let mut quoted = String::from("\"");
        for c in value.chars() {
            match c {
                '\\' => quoted.push_str("\\\\"),
                '"' => quoted.push_str("\\\""),
                '\n' => quoted.push_str("\\n"),
                '\r' => quoted.push_str("\\r"),
                other => quoted.push(other),
            }
        }
        quoted.push('"');
        quoted
    };
    // The native reader expands `${...}` in every form. Compose expands `$`
    // inside double quotes, where the native reader keeps `$$` as written.
    let dollar = value.contains("${") || (value.contains('$') && quoted.starts_with('"'));
    (!dollar).then_some(quoted)
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

fn assignment(lines: &mut String, name: &str, value: &str) {
    match env_value(value) {
        Some(written) => {
            let _ = writeln!(lines, "{name}={written}");
        }
        None => {
            let _ = writeln!(
                lines,
                "# no single line keeps this value for both Compose and native commands; copy your current line:"
            );
            let _ = writeln!(lines, "# {name}=");
        }
    }
}

fn migrate_lines(name: &str, value: &str, source: &str, setting: Option<&Setting>) -> String {
    let mut lines = String::new();
    if let Some(help) = setting
        .map(|s| first_line(s.description))
        .filter(|h| !h.is_empty())
    {
        let _ = writeln!(lines, "# {help}");
    }
    if source.contains("renamed") {
        let _ = writeln!(lines, "# was {source}");
    }
    match classify(setting, name, value, source) {
        Shown::Plain(value) => assignment(&mut lines, name, &value),
        Shown::Count(_) if !from_file(name, source) => {
            let joined: Vec<&str> = list_entries(value).collect();
            assignment(&mut lines, name, &joined.join(","));
        }
        Shown::Phone(masked) => {
            let _ = writeln!(
                lines,
                "# phone number not printed ({masked}); copy your current line:"
            );
            let _ = writeln!(lines, "# {name}=");
        }
        Shown::RedactedUrl(stripped) => {
            let safe = single_line(&stripped);
            let _ = writeln!(
                lines,
                "# credentials not printed ({safe}); copy your current line:"
            );
            let _ = writeln!(lines, "# {name}=");
        }
        Shown::Hidden | Shown::Count(_) => {
            if from_file(name, source) {
                let _ = writeln!(
                    lines,
                    "# read from a file; copy your current {source} line, the path is not shown here:"
                );
                let _ = writeln!(lines, "# {name}_FILE=");
            } else if is_transport(name, setting) {
                let _ = writeln!(
                    lines,
                    "# set in {source}, not printed; copy your current line:"
                );
                let _ = writeln!(lines, "# {name}=");
            } else {
                let _ = writeln!(lines, "# secret, not printed; copy your current line:");
                let _ = writeln!(lines, "# {name}=");
            }
        }
    }
    lines
}

/// The 9.x docker-compose.yml gives the backup only `.env`, and its
/// `environment:` block sets the Telegram credentials from that file.
const TELEGRAM_ENV_USE: &str = "\
# The docker-compose.yml shipped with 9.x reads only .env. To use this file,
# add it to the backup's env_file list and delete the backup's TELEGRAM_*
# entries under environment:, which would replace these values with empty
# ones. Until then, keep these lines in .env. Never give this file to the viewer.
";

fn migrate(reg: &Registry, report: &Report) -> Output {
    let mut err = String::new();
    for notice in &report.notices {
        let _ = writeln!(err, "notice: {notice}");
    }
    for error in &report.errors {
        let _ = writeln!(err, "error: {error}");
    }
    for warning in &report.warnings {
        let _ = writeln!(err, "warning: {warning}");
    }
    if !report.errors.is_empty() {
        let _ = writeln!(
            err,
            "config migrate: nothing printed until the {} above are fixed",
            plural(report.errors.len(), "error", "errors")
        );
        return Output {
            stdout: String::new(),
            stderr: err,
            code: EXIT_INVALID,
        };
    }

    // file -> group -> entries, each kept in name order by the BTreeMap.
    let mut env_file: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut telegram_file: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let (mut defaults, mut ignored) = (0usize, Vec::new());
    for (name, value) in &report.values {
        let setting = (reg.lookup)(name);
        if setting.as_ref().is_some_and(|s| s.ignored) {
            ignored.push(name.as_str());
            continue;
        }
        if !report
            .sources
            .get(name)
            .is_some_and(|source| from_file(name, source))
            && equals_default(setting.as_ref(), value)
            // Compose's fallback for this one differs from the default.
            && name != "POSTGRES_HOST"
        {
            defaults += 1;
            continue;
        }
        let source = report.sources.get(name).map_or("", String::as_str);
        if is_empty_secret(name, value, source, setting.as_ref()) {
            continue;
        }
        let lines = migrate_lines(name, value, source, setting.as_ref());
        let target = if belongs_in_telegram_env(name, setting.as_ref()) {
            &mut telegram_file
        } else {
            &mut env_file
        };
        target.entry(group_of(name)).or_default().push(lines);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Printed by `archive-tg config migrate` from the {} settings.",
        role_name(report.role)
    );
    out.push_str(
        "# 9.x names are written with their v10 names. Commented lines need your value.\n",
    );
    if defaults > 0 {
        let _ = writeln!(
            out,
            "# Left out: {} equal to the default.",
            plural(defaults, "setting", "settings")
        );
    }
    if !ignored.is_empty() {
        let _ = writeln!(out, "# Left out, ignored by v10: {}.", ignored.join(", "));
    }
    for (title, groups) in [
        (".env (read by the backup and the viewer)", &env_file),
        ("telegram.env (read only by the backup)", &telegram_file),
    ] {
        let _ = writeln!(out, "\n# ===== {title} =====");
        if title.starts_with("telegram.env") {
            out.push_str(TELEGRAM_ENV_USE);
        }
        if groups.is_empty() {
            out.push_str("# (nothing to set)\n");
        }
        for (group, entries) in groups {
            let _ = writeln!(out, "\n# --- {group} ---");
            for entry in entries {
                out.push_str(entry);
            }
        }
    }
    Output {
        stdout: out,
        stderr: err,
        code: EXIT_OK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io;

    const CANARY: &str = "CANARY-s3cr3t-7f1d";
    const FILE_CANARY: &str = "FILECANARY-0a9b";

    fn row(name: &'static str) -> Setting {
        Setting {
            name,
            default: None,
            secret: false,
            list: false,
            file: false,
            backup_only: false,
            viewer_only: false,
            ignored: false,
            url: false,
            description: "",
        }
    }

    fn table() -> Vec<Setting> {
        vec![
            Setting {
                secret: true,
                file: true,
                backup_only: true,
                description: "Telegram API hash.",
                ..row("TELEGRAM_API_HASH")
            },
            Setting {
                backup_only: true,
                ..row("TELEGRAM_PHONE")
            },
            Setting {
                secret: true,
                file: true,
                backup_only: true,
                ..row("TG_ACCOUNT_<N>_API_HASH")
            },
            Setting {
                backup_only: true,
                ..row("TG_ACCOUNT_<N>_CHAT_TYPES")
            },
            Setting {
                secret: true,
                file: true,
                viewer_only: true,
                description: "Viewer login password.\nSecond line.",
                ..row("VIEWER_PASSWORD")
            },
            Setting {
                default: Some("8000"),
                viewer_only: true,
                ..row("VIEWER_PORT")
            },
            Setting {
                default: Some("/data/backups/telegram_backup.db"),
                description: "SQLite database file.",
                ..row("DB_PATH")
            },
            Setting {
                list: true,
                file: true,
                backup_only: true,
                ..row("GROUPS_INCLUDE_CHAT_IDS")
            },
            Setting {
                default: Some("0 3 * * *"),
                backup_only: true,
                ..row("SCHEDULE")
            },
            Setting {
                secret: true,
                backup_only: true,
                ..row("PROXY_PASSWORD")
            },
            Setting {
                ignored: true,
                ..row("LISTEN_ALBUMS")
            },
            Setting {
                default: Some("INFO"),
                ..row("LOG_LEVEL")
            },
            Setting {
                secret: true,
                default: Some("built-in"),
                ..row("SECRET_WITH_DEFAULT")
            },
        ]
    }

    fn lookup(name: &str) -> Option<Setting> {
        let template = match name.strip_prefix("TG_ACCOUNT_") {
            Some(rest) => {
                let digits = rest.chars().take_while(char::is_ascii_digit).count();
                if digits == 0 {
                    name.to_owned()
                } else {
                    format!("TG_ACCOUNT_<N>{}", &rest[digits..])
                }
            }
            None => name.to_owned(),
        };
        table().into_iter().find(|s| s.name == template)
    }

    fn docs() -> String {
        "# Environment variables\n\n| Name |\n".to_owned()
    }

    const TEST_REGISTRY: Registry = Registry {
        lookup,
        settings: table,
        docs,
    };

    fn report(role: Role, entries: &[(&str, &str, &str)]) -> Report {
        let mut values = BTreeMap::new();
        let mut sources = BTreeMap::new();
        for (name, value, source) in entries {
            values.insert((*name).to_owned(), (*value).to_owned());
            sources.insert((*name).to_owned(), (*source).to_owned());
        }
        Report {
            role,
            values,
            sources,
            notices: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
            rollback: Vec::new(),
            from_file: Default::default(),
            container: false,
        }
    }

    fn backup() -> Report {
        report(
            Role::Backup,
            &[
                ("TELEGRAM_API_HASH", CANARY, "telegram.env"),
                ("TELEGRAM_PHONE", "+15551234567", "telegram.env"),
                (
                    "TG_ACCOUNT_2_API_HASH",
                    FILE_CANARY,
                    "TG_ACCOUNT_2_API_HASH_FILE",
                ),
                ("TG_ACCOUNT_2_CHAT_TYPES", "groups,channels", "telegram.env"),
                ("VIEWER_PASSWORD", FILE_CANARY, "VIEWER_PASSWORD_FILE"),
                (
                    "DB_PATH",
                    "/data/db/telegram_backup.db",
                    "DATABASE_DIR (renamed)",
                ),
                (
                    "GROUPS_INCLUDE_CHAT_IDS",
                    "-1001234567890,\n-1009876543210, 42",
                    ".env",
                ),
                ("SCHEDULE", "0 3 * * *", "environment"),
                ("PROXY_PASSWORD", CANARY, "environment"),
                ("LISTEN_ALBUMS", "true", "environment"),
                ("LOG_LEVEL", "DEBUG # verbose", ".env"),
            ],
        )
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn call(report: &Report, words: &[&str]) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
        let code = run_with(&TEST_REGISTRY, &args(words), report, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).expect("utf-8 stdout"),
            String::from_utf8(err).expect("utf-8 stderr"),
        )
    }

    #[test]
    fn parses_commands_and_flags() {
        assert_eq!(
            parse(&args(&["check", "--strict", "--for", "9"])),
            Ok(Command::Check {
                strict: true,
                for9: true
            })
        );
        assert_eq!(
            parse(&args(&["check", "--for=9"])),
            Ok(Command::Check {
                strict: false,
                for9: true
            })
        );
        assert_eq!(
            parse(&args(&["show", "--json", "--all"])),
            Ok(Command::Show {
                all: true,
                json: true
            })
        );
        assert_eq!(parse(&args(&["migrate"])), Ok(Command::Migrate));
        assert_eq!(parse(&args(&["docs"])), Ok(Command::Docs));
        assert_eq!(parse(&args(&["show", "--help"])), Ok(Command::Help));
        assert_eq!(parse(&args(&["help"])), Ok(Command::Help));
    }

    #[test]
    fn help_and_for_error_name_later_9x_releases() {
        let (_, help_out, _) = call(&backup(), &["--help"]);
        assert!(
            help_out.contains(
                "9.14.2
and later 9.x"
            ),
            "help should name 9.14.2 and later 9.x:\n{help_out}"
        );
        let (code, _, err) = call(&backup(), &["check", "--for", "8"]);
        assert_eq!(code, EXIT_USAGE);
        assert!(
            err.contains("9.14.2 or later 9.x, including 9.15.x"),
            "--for error should name 9.14.2 or later 9.x, including 9.15.x:\n{err}"
        );
    }

    #[test]
    fn usage_mistakes_exit_two() {
        let r = backup();
        let cases: [&[&str]; 8] = [
            &[],
            &["frobnicate"],
            &["check", "--for", "8"],
            &["check", "--for"],
            &["check", "--loose"],
            &["show", "--yaml"],
            &["migrate", "--write"],
            &["docs", "extra"],
        ];
        for words in cases {
            let (code, out, err) = call(&r, words);
            assert_eq!(code, EXIT_USAGE, "{words:?}");
            assert!(out.is_empty(), "{words:?}");
            assert!(
                err.starts_with("error: ") && err.contains("usage:"),
                "{words:?}"
            );
        }
        let (code, out, _) = call(&r, &["--help"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("usage:"));
    }

    #[test]
    fn check_exit_codes_follow_errors_warnings_and_strict() {
        let mut r = report(Role::Viewer, &[]);
        let (code, out, _) = call(&r, &["check"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("config check (viewer): valid (0 errors, 0 warnings)"));

        r.warnings
            .push("VIEWER_USERNAME is set without VIEWER_PASSWORD".into());
        assert_eq!(call(&r, &["check"]).0, EXIT_OK);
        let (code, out, _) = call(&r, &["check", "--strict"]);
        assert_eq!(code, EXIT_INVALID);
        assert!(out.contains("invalid under --strict (0 errors, 1 warning)"));

        r.errors.push("VIEWER_PORT: \"x\" is not a port".into());
        let (code, out, _) = call(&r, &["check"]);
        assert_eq!(code, EXIT_INVALID);
        assert!(out.contains("error: VIEWER_PORT"));
        assert!(out.contains("invalid (1 error, 1 warning)"));
        assert!(out.contains("config check` again"));
    }

    #[test]
    fn the_retry_hint_repeats_the_same_check() {
        let mut viewer = report(Role::Viewer, &[]);
        viewer.warnings.push("a warning".into());
        let (_, out, _) = call(&viewer, &["check", "--strict"]);
        assert!(
            out.contains("run `archive-tg viewer config check --strict` again"),
            "{out}"
        );
        let mut backup = report(Role::Backup, &[]);
        backup.rollback.push("9.x cannot load a file".into());
        let (code, out, _) = call(&backup, &["check", "--for", "9", "--strict"]);
        assert_eq!(code, EXIT_INVALID);
        assert!(
            out.contains("run `archive-tg config check --strict --for 9` again"),
            "{out}"
        );
        backup.errors.push("an error".into());
        let (_, out, _) = call(&backup, &["check"]);
        assert!(out.contains("run `archive-tg config check` again"), "{out}");
        // The hint cannot know the selected file, so it names the option.
        assert!(
            out.contains("again with the same `--env-file PATH` if you gave one"),
            "{out}"
        );
        // A passing check prints no retry hint.
        let (code, out, _) = call(&report(Role::Viewer, &[]), &["check", "--strict"]);
        assert_eq!(code, EXIT_OK);
        assert!(!out.contains("again"), "{out}");
    }

    #[test]
    fn native_check_failure_omits_docker_compose() {
        let mut r = report(Role::Backup, &[]);
        r.errors.push("BATCH_SIZE: expected an integer.".into());
        let (code, out, _) = call(&r, &["check"]);
        assert_eq!(code, EXIT_INVALID);
        assert!(
            !out.contains("docker compose"),
            "native config check should not suggest docker compose:\n{out}"
        );
    }

    #[test]
    fn rollback_items_appear_only_with_for_9_and_count_as_warnings() {
        let mut r = report(Role::Backup, &[]);
        r.rollback
            .push("VIEWER_PASSWORD_FILE: 9.14.2 cannot read secrets from files".into());
        let (code, out, _) = call(&r, &["check"]);
        assert_eq!(code, EXIT_OK);
        assert!(!out.contains("rollback:"));

        let (code, out, _) = call(&r, &["check", "--for", "9"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("rollback: VIEWER_PASSWORD_FILE"));
        assert!(out.contains("1 warning"));
        assert_eq!(
            call(&r, &["check", "--for", "9", "--strict"]).0,
            EXIT_INVALID
        );

        r.rollback.clear();
        let (_, out, _) = call(&r, &["check", "--for", "9"]);
        assert!(
            out.contains(
                "rollback: 9.14.2 and later 9.x (including 9.15.x) read every setting here"
            )
        );
    }

    #[test]
    fn empty_secrets_are_not_shown_as_set_or_migrated() {
        let r = report(
            Role::Backup,
            &[
                ("DATABASE_URL", "", "environment"),
                (
                    "TELEGRAM_API_HASH",
                    "0123456789abcdef0123456789abcdef",
                    "environment",
                ),
                ("DB_TYPE", "sqlite", "environment"),
            ],
        );
        let (code, out, err) = call(&r, &["show", "--all"]);
        assert_eq!(code, EXIT_OK, "{err}");
        let db_line = out
            .lines()
            .find(|l| l.split_whitespace().next() == Some("DATABASE_URL"))
            .unwrap_or_else(|| panic!("no DATABASE_URL row in\n{out}"));
        assert!(
            !db_line.contains("<set>"),
            "empty secret DATABASE_URL shown as <set>: {db_line}"
        );
        let hash_line = out
            .lines()
            .find(|l| l.split_whitespace().next() == Some("TELEGRAM_API_HASH"))
            .unwrap_or_else(|| panic!("no TELEGRAM_API_HASH row in\n{out}"));
        assert!(
            hash_line.contains("<set>"),
            "non-empty secret TELEGRAM_API_HASH missing <set>: {hash_line}"
        );
        let (code, mig, err) = call(&r, &["migrate"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            !mig.contains("DATABASE_URL"),
            "empty secret DATABASE_URL appeared in config migrate:\n{mig}"
        );
    }

    #[test]
    fn show_hides_defaults_redacts_secrets_and_counts_lists() {
        let (code, out, err) = call(&backup(), &["show"]);
        assert_eq!(code, EXIT_OK, "{err}");
        let line = |name: &str| {
            out.lines()
                .find(|l| l.split_whitespace().next() == Some(name))
                .unwrap_or_else(|| panic!("no row {name} in\n{out}"))
                .to_owned()
        };
        assert!(out.starts_with("SETTING"));
        assert!(
            !out.contains("SCHEDULE"),
            "default value must be hidden:\n{out}"
        );
        assert!(line("TELEGRAM_API_HASH").contains("<set>"));
        assert!(line("TG_ACCOUNT_2_API_HASH").contains("TG_ACCOUNT_2_API_HASH_FILE"));
        assert!(line("VIEWER_PASSWORD").contains("<set>"));
        assert!(line("GROUPS_INCLUDE_CHAT_IDS").contains("3 ids"));
        assert!(line("TG_ACCOUNT_2_CHAT_TYPES").contains("groups,channels"));
        assert!(line("TELEGRAM_PHONE").contains("+15••••••567"));
        assert!(line("DB_PATH").contains("DATABASE_DIR (renamed)"));
        assert!(line("LISTEN_ALBUMS").contains("(ignored)"));
        assert!(!out.contains("5551234"));
    }

    #[test]
    fn show_all_lists_role_defaults_but_not_templates() {
        let viewer = report(Role::Viewer, &[]);
        let (code, out, _) = call(&viewer, &["show", "--all"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("VIEWER_PORT"));
        assert!(out.contains("8000"));
        assert!(out.contains("DB_PATH"));
        assert!(out.contains("LOG_LEVEL"));
        assert!(
            !out.contains("SCHEDULE"),
            "backup-only setting on the viewer:\n{out}"
        );
        assert!(!out.contains("<N>"));
        assert!(!out.contains("LISTEN_ALBUMS"));
        assert!(out.contains("VIEWER_PASSWORD"));
        assert!(out.contains("(unset)"));
        assert!(out.contains("<default>"));
        assert!(!out.contains("built-in"));

        let (_, out, _) = call(&backup(), &["show", "--all"]);
        assert!(
            out.contains("SCHEDULE"),
            "explicit default shows under --all:\n{out}"
        );
        assert!(!out.contains("VIEWER_PORT"));
    }

    #[test]
    fn show_withholds_settings_when_invalid() {
        let mut r = backup();
        r.errors.push("SCHEDULE: not a cron expression".into());
        let (code, out, err) = call(&r, &["show"]);
        assert_eq!(code, EXIT_INVALID);
        assert!(out.is_empty());
        assert!(err.contains("error: SCHEDULE") && err.contains("withheld"));

        let (code, out, _) = call(&r, &["show", "--json"]);
        assert_eq!(code, EXIT_INVALID);
        let doc: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(doc["valid"], false);
        assert!(doc.get("settings").is_none());
        assert_eq!(doc["errors"][0], "SCHEDULE: not a cron expression");
    }

    #[test]
    fn show_json_is_structured_and_redacted() {
        let (code, out, _) = call(&backup(), &["show", "--json"]);
        assert_eq!(code, EXIT_OK);
        let doc: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(doc["role"], "backup");
        assert_eq!(doc["valid"], true);
        let find = |name: &str| {
            doc["settings"]
                .as_array()
                .expect("settings")
                .iter()
                .find(|s| s["name"] == name)
                .unwrap_or_else(|| panic!("no {name}"))
                .clone()
        };
        let hash = find("TELEGRAM_API_HASH");
        assert_eq!(hash["value"], serde_json::Value::Null);
        assert_eq!(hash["redacted"], true);
        assert_eq!(find("GROUPS_INCLUDE_CHAT_IDS")["count"], 3);
        assert_eq!(find("DB_PATH")["value"], "/data/db/telegram_backup.db");
        assert_eq!(find("DB_PATH")["source"], "DATABASE_DIR (renamed)");
    }

    #[test]
    fn migrate_prints_a_cleaned_env_with_placeholders() {
        let (code, out, _) = call(&backup(), &["migrate"]);
        assert_eq!(code, EXIT_OK);
        let (env, telegram) = out
            .split_once("# ===== telegram.env")
            .expect("telegram.env section");
        // Renamed value with its v10 name and a note.
        assert!(
            env.contains("# was DATABASE_DIR (renamed)\nDB_PATH=/data/db/telegram_backup.db\n")
        );
        assert!(env.contains("# SQLite database file.\n"));
        // Lists are joined onto one line.
        assert!(env.contains("GROUPS_INCLUDE_CHAT_IDS=-1001234567890,-1009876543210,42\n"));
        // Inline comment kept inside quotes, so it stays part of the value.
        assert!(env.contains("LOG_LEVEL='DEBUG # verbose'\n"));
        // Viewer secret from a file: commented placeholder in .env.
        assert!(env.contains("# VIEWER_PASSWORD_FILE=\n"));
        assert!(env.contains("# Viewer login password.\n"));
        assert!(!env.contains("Second line"));
        // Defaults and ignored names are left out, and said so.
        assert!(!out.contains("SCHEDULE="));
        assert!(out.contains("Left out: 1 setting equal to the default."));
        assert!(out.contains("Left out, ignored by v10: LISTEN_ALBUMS."));
        assert!(!out.contains("LISTEN_ALBUMS="));
        // Telegram credentials and backup-only secrets go to telegram.env.
        assert!(!env.contains("TELEGRAM_") && !env.contains("PROXY_PASSWORD"));
        assert!(telegram.contains("# --- TG_ACCOUNT_2 ---"));
        assert!(telegram.contains("TG_ACCOUNT_2_CHAT_TYPES=groups,channels\n"));
        assert!(telegram.contains("# TG_ACCOUNT_2_API_HASH_FILE=\n"));
        assert!(
            telegram
                .contains("# secret, not printed; copy your current line:\n# TELEGRAM_API_HASH=\n")
        );
        assert!(telegram.contains("# PROXY_PASSWORD=\n"));
        assert!(telegram.contains("# TELEGRAM_PHONE=\n"));
        // Every active line is NAME=value; every placeholder is commented.
        for line in out.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
            assert!(line.contains('=') && !line.ends_with('='), "{line}");
        }
    }

    #[test]
    fn migrate_refuses_invalid_input() {
        let mut r = backup();
        r.errors.push("DB_PATH: not absolute".into());
        let (code, out, err) = call(&r, &["migrate"]);
        assert_eq!(code, EXIT_INVALID);
        assert!(out.is_empty());
        assert!(err.contains("nothing printed"));
    }

    #[test]
    fn migrate_quotes_a_joined_list_the_reader_would_cut() {
        let r = report(
            Role::Viewer,
            &[("AUTH_PROXY_ADMIN_USERS", "Jane # Doe,\nMax", "environment")],
        );
        let real = |r: &Report, words: &[&str]| {
            let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
            let code = run(&args(words), r, &mut out, &mut err);
            (code, String::from_utf8(out).expect("utf-8 stdout"))
        };
        let (code, out) = real(&r, &["migrate"]);
        assert_eq!(code, EXIT_OK);
        let line = out
            .lines()
            .find(|l| l.starts_with("AUTH_PROXY_ADMIN_USERS="))
            .expect("list line");
        let (read, warnings) = crate::env::Env::default().dotenv(line);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(read.get("AUTH_PROXY_ADMIN_USERS"), Some("Jane # Doe,Max"));
    }

    #[test]
    fn a_value_with_spaces_is_not_the_default() {
        // The database connection keeps the space, so it names another database.
        let r = report(
            Role::Backup,
            &[
                ("POSTGRES_DB", "telegram_backup ", ".env"),
                ("POSTGRES_USER", "telegram", ".env"),
            ],
        );
        let real = |r: &Report, words: &[&str]| {
            let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
            let code = run(&args(words), r, &mut out, &mut err);
            (code, String::from_utf8(out).expect("utf-8 stdout"))
        };
        let (code, out) = real(&r, &["migrate"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("POSTGRES_DB='telegram_backup '\n"), "{out}");
        assert!(!out.contains("POSTGRES_USER="), "{out}");
        let (_, shown) = real(&r, &["show"]);
        assert!(shown.contains("POSTGRES_DB"), "{shown}");
        assert!(!shown.contains("POSTGRES_USER"), "{shown}");
    }

    #[test]
    fn no_command_prints_a_secret_file_content_or_full_phone() {
        let mut r = backup();
        r.warnings
            .push("TELEGRAM_API_HASH reached the viewer".into());
        r.rollback
            .push("VIEWER_PASSWORD_FILE: 9.14.2 cannot read it".into());
        let mut invalid = backup();
        invalid.errors.push("SCHEDULE: bad".into());
        let cases: [&[&str]; 7] = [
            &["check", "--for", "9"],
            &["show"],
            &["show", "--all"],
            &["show", "--json"],
            &["show", "--all", "--json"],
            &["migrate"],
            &["docs"],
        ];
        for report in [&r, &invalid] {
            for words in cases {
                let (_, out, err) = call(report, words);
                for text in [&out, &err] {
                    assert!(!text.contains(CANARY), "{words:?} leaked a secret");
                    assert!(!text.contains(FILE_CANARY), "{words:?} leaked file content");
                    assert!(!text.contains("+15551234567"), "{words:?} leaked a phone");
                }
            }
        }
    }

    #[test]
    fn unknown_names_are_hidden() {
        let r = report(Role::Backup, &[("SOMETHING_NEW", CANARY, "environment")]);
        let (_, out, _) = call(&r, &["show"]);
        assert!(out.contains("<set>") && !out.contains(CANARY));
        let (_, out, _) = call(&r, &["migrate"]);
        assert!(out.contains("# SOMETHING_NEW=\n") && !out.contains(CANARY));
    }

    #[test]
    fn docs_prints_the_registry_page() {
        let (code, out, err) = call(&report(Role::Backup, &[]), &["docs"]);
        assert_eq!(code, EXIT_OK);
        assert_eq!(out, docs());
        assert!(err.is_empty());
    }

    #[test]
    fn real_registry_docs_are_passed_through() {
        let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
        let code = run(
            &args(&["docs"]),
            &report(Role::Backup, &[]),
            &mut out,
            &mut err,
        );
        assert_eq!(code, EXIT_OK);
        assert_eq!(String::from_utf8(out).expect("utf-8"), registry::docs());
    }

    struct Broken;

    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_a_failed_stdout_write_is_an_error() {
        let r = backup();
        let mut err = Vec::<u8>::new();
        let code = run_with(&TEST_REGISTRY, &args(&["show"]), &r, &mut Broken, &mut err);
        assert_eq!(code, EXIT_IO);
        assert!(
            String::from_utf8(err)
                .expect("utf-8")
                .contains("cannot write")
        );

        let code = run_with(
            &TEST_REGISTRY,
            &args(&["nope"]),
            &r,
            &mut Vec::<u8>::new(),
            &mut Broken,
        );
        // Diagnostics are best effort: the command's own result stands.
        assert_eq!(code, EXIT_USAGE);
    }

    #[test]
    fn env_values_round_trip_shapes() {
        let env_value = |value: &str| env_value(value).unwrap_or_else(|| panic!("{value:?}"));
        assert_eq!(env_value("plain-1.0"), "plain-1.0");
        assert_eq!(env_value(""), "");
        assert_eq!(env_value("0 3 * * *"), "'0 3 * * *'");
        assert_eq!(env_value("a\nb"), "\"a\\nb\"");
        // Read the emitted line back with the same dotenv reader.
        for value in [
            "archive\\",
            "C:\\data\\",
            "a\\b",
            "a\\\\b",
            "it's",
            "0 3 * * *",
            "a\nb",
            "plain",
            "",
            "tab\tand \"quote\"\\",
            "a$b",
            "$HOME/archive",
            "a\rb",
            "end\r",
        ] {
            let line = format!("NAME={}\n", env_value(value));
            let (read, warnings) = crate::env::Env::default().dotenv(&line);
            assert!(warnings.is_empty(), "{line:?}: {warnings:?}");
            assert_eq!(read.get("NAME"), Some(value), "{line:?}");
        }
        assert_eq!(mask_phone("+15551234567"), "+15••••••567");
        assert_eq!(mask_phone("12345"), "•••••");
        // Separators are not digits: mask by digit, never by position.
        assert_eq!(mask_phone("+12-345"), "••••••");
        assert_eq!(mask_phone("+1 555 123-4567"), "+15••••••567");
        assert_eq!(mask_phone("(555) 123-4567"), "555••••567");
        assert_eq!(mask_phone("+12+345"), "••••••");
        assert_eq!(mask_phone("+1+555+123+4567"), "+15••••••567");
        for formatted in [
            "+12-345",
            "+1 555 123-4567",
            "(555) 123-4567",
            "+12+345",
            "1+2+3+4+5+6+7",
        ] {
            let digits = mask_phone(formatted)
                .chars()
                .filter(char::is_ascii_digit)
                .count();
            assert!(digits <= 6, "{formatted}");
        }
        assert_eq!(group_of("TG_ACCOUNT_12_PHONE_NUMBER"), "TG_ACCOUNT_12");
        assert_eq!(group_of("VIEWER_PORT"), "VIEWER");
    }

    /// Run a command with the real registry.
    fn real(r: &Report, words: &[&str]) -> String {
        let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
        assert_eq!(run(&args(words), r, &mut out, &mut err), EXIT_OK);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn migrate_never_writes_a_dollar_sign_that_reads_back_differently() {
        for value in ["/tmp/a'$b.db", "/tmp/${HOME}.db", "/tmp/a$b.db"] {
            let out = real(
                &report(Role::Backup, &[("DB_PATH", value, ".env")]),
                &["migrate"],
            );
            // Reload the output as the native reader does.
            let (read, _) = crate::env::Env::default().dotenv(&out);
            match read.get("DB_PATH") {
                Some(back) => assert_eq!(back, value, "{out}"),
                None => assert!(
                    out.contains("copy your current line:\n# DB_PATH=\n"),
                    "{out}"
                ),
            }
        }
        // Control: a dollar sign without braces or quotes is written as is.
        let out = real(
            &report(Role::Backup, &[("DB_PATH", "/tmp/a$b.db", ".env")]),
            &["migrate"],
        );
        assert!(out.contains("DB_PATH='/tmp/a$b.db'\n"), "{out}");
    }

    #[test]
    fn migrate_says_how_the_shipped_compose_file_reads_telegram_env() {
        let out = real(&backup(), &["migrate"]);
        let (_, telegram) = out.split_once("# ===== telegram.env").unwrap();
        let header: String = telegram
            .lines()
            .skip(1)
            .take_while(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        for words in ["env_file", "environment:", "TELEGRAM_", ".env", "viewer"] {
            assert!(header.contains(words), "{words}: {header}");
        }
    }

    #[test]
    fn from_file_matches_exact_name_file_only() {
        let r = report(
            Role::Backup,
            &[
                ("BATCH_SIZE", "8", "/tmp/MY_FILES/.env"),
                ("VIEWER_PASSWORD", FILE_CANARY, "VIEWER_PASSWORD_FILE"),
                (
                    "GLOBAL_INCLUDE_CHAT_IDS",
                    "-100123",
                    "INCLUDE_CHAT_IDS (renamed, INCLUDE_CHAT_IDS_FILE)",
                ),
            ],
        );
        let shown = real(&r, &["show"]);
        assert!(
            shown.contains("BATCH_SIZE")
                && shown.contains("8")
                && !shown.contains("BATCH_SIZE                 <set>"),
            "BATCH_SIZE was hidden as <set>: {shown}"
        );
        let migrated = real(&r, &["migrate"]);
        assert!(
            migrated.contains("\nBATCH_SIZE=8\n") && !migrated.contains("# BATCH_SIZE_FILE="),
            "BATCH_SIZE was treated as _FILE in migrate: {migrated}"
        );
        assert!(
            migrated.contains("# VIEWER_PASSWORD_FILE="),
            "real VIEWER_PASSWORD_FILE should remain hidden: {migrated}"
        );
        assert!(
            migrated.contains("# GLOBAL_INCLUDE_CHAT_IDS_FILE="),
            "renamed _FILE source should remain hidden: {migrated}"
        );
    }

    #[test]
    fn migrate_keeps_an_explicit_postgres_host() {
        // Compose falls back to the postgres service, not to localhost.
        let r = report(Role::Backup, &[("POSTGRES_HOST", "localhost", ".env")]);
        assert!(real(&r, &["migrate"]).contains("\nPOSTGRES_HOST=localhost\n"));
        // Control: another default value is still left out.
        let r = report(Role::Backup, &[("POSTGRES_PORT", "5432", ".env")]);
        assert!(!real(&r, &["migrate"]).contains("POSTGRES_PORT="));
    }

    #[test]
    fn show_strips_userinfo_from_url_settings_in_text_and_json() {
        let call_real = |r: &Report, words: &[&str]| {
            let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
            let code = run(&args(words), r, &mut out, &mut err);
            (
                code,
                String::from_utf8(out).expect("utf-8 stdout"),
                String::from_utf8(err).expect("utf-8 stderr"),
            )
        };
        let r = report(
            Role::Backup,
            &[
                (
                    "TRANSCRIPTION_URL",
                    "https://alice:s3cr3t@akou.example.invalid/api",
                    "env",
                ),
                (
                    "TRANSCRIPTION_CALLBACK_URL",
                    "https://cbuser:cbpass@viewer.example.invalid/internal/transcription",
                    "env",
                ),
            ],
        );
        let (code, out, err) = call_real(&r, &["show"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            !out.contains("alice") && !out.contains("s3cr3t"),
            "leaked credentials in text:\n{out}"
        );
        assert!(
            !out.contains("cbuser") && !out.contains("cbpass"),
            "leaked callback credentials in text:\n{out}"
        );
        assert!(
            out.contains("https://akou.example.invalid/api"),
            "missing stripped URL:\n{out}"
        );
        assert!(
            out.contains("https://viewer.example.invalid/internal/transcription"),
            "missing stripped callback URL:\n{out}"
        );

        let (code, json_out, err) = call_real(&r, &["show", "--json"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            !json_out.contains("alice") && !json_out.contains("s3cr3t"),
            "leaked credentials in json:\n{json_out}"
        );
        assert!(
            !json_out.contains("cbuser") && !json_out.contains("cbpass"),
            "leaked callback credentials in json:\n{json_out}"
        );
        let doc: serde_json::Value = serde_json::from_str(&json_out).expect("json");
        let find = |name: &str| {
            doc["settings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(
            find("TRANSCRIPTION_URL")["value"],
            "https://akou.example.invalid/api"
        );
        assert_eq!(find("TRANSCRIPTION_URL")["redacted"], true);
        assert_eq!(
            find("TRANSCRIPTION_CALLBACK_URL")["value"],
            "https://viewer.example.invalid/internal/transcription"
        );
        assert_eq!(find("TRANSCRIPTION_CALLBACK_URL")["redacted"], true);

        let rv = report(
            Role::Viewer,
            &[
                (
                    "HEALTHCHECK_URL",
                    "http://hcuser:hcpass@127.0.0.1:8000/api/health",
                    "env",
                ),
                (
                    "OIDC_ISSUER",
                    "https://ouser:opass@idp.example.invalid/realms/main",
                    "env",
                ),
                (
                    "OIDC_REDIRECT_URI",
                    "https://ruser:rpass@viewer.example.invalid/auth/oidc/callback",
                    "env",
                ),
            ],
        );
        let (code, vout, err) = call_real(&rv, &["show"]);
        assert_eq!(code, EXIT_OK, "{err}");
        for secret in ["hcuser", "hcpass", "ouser", "opass", "ruser", "rpass"] {
            assert!(
                !vout.contains(secret),
                "leaked {secret} in viewer text:\n{vout}"
            );
        }
        assert!(vout.contains("http://127.0.0.1:8000/api/health"));
        assert!(vout.contains("https://idp.example.invalid/realms/main"));
        assert!(vout.contains("https://viewer.example.invalid/auth/oidc/callback"));
    }

    #[test]
    fn show_hides_url_with_at_without_scheme_or_remaining_after_strip() {
        let call_real = |r: &Report, words: &[&str]| {
            let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
            let code = run(&args(words), r, &mut out, &mut err);
            (
                code,
                String::from_utf8(out).expect("utf-8 stdout"),
                String::from_utf8(err).expect("utf-8 stderr"),
            )
        };
        let tricky = [
            "https://usr:qx7/z9v@akou.example.invalid/api",
            "https://usr:qx7?z9v@akou.example.invalid/api",
            "https://usr:qx7#z9v@akou.example.invalid/api",
            "usr:qx7z9v@akou.example.invalid:80",
            "//usr:qx7z9v@akou.example.invalid",
            "https:/usr:qx7z9v@akou.example.invalid",
            "https:usr:qx7z9v@akou.example.invalid",
        ];
        for raw in tricky {
            let r = report(Role::Backup, &[("TRANSCRIPTION_URL", raw, "env")]);
            for cmd in [
                &["show"][..],
                &["show", "--json"][..],
                &["show", "--all"][..],
                &["migrate"][..],
                &["check"][..],
            ] {
                let (_, out, err) = call_real(&r, cmd);
                let combined = format!(
                    "{out}
{err}"
                );
                for piece in ["qx7", "z9v"] {
                    assert!(
                        !combined.contains(piece),
                        "cmd={cmd:?} raw={raw:?} leaked {piece:?}:
{combined}"
                    );
                }
            }
        }

        // Generated test: insert 1 and 2 of `/`, `?`, `#`, `@`, `:` at every position of secret `qx7z9v`.
        let base = "qx7z9v";
        let specials = ['/', '?', '#', '@', ':'];
        let mut secrets = Vec::new();
        for pos in 0..=base.len() {
            for &c1 in &specials {
                let mut s1 = base.to_owned();
                s1.insert(pos, c1);
                secrets.push(s1.clone());
                for pos2 in pos..=s1.len() {
                    for &c2 in &specials {
                        let mut s2 = s1.clone();
                        s2.insert(pos2, c2);
                        secrets.push(s2);
                    }
                }
            }
        }
        // Every 3-letter window of `base` (characters that never appear in fixed CLI text).
        let base_pieces: Vec<&str> = (0..=base.len() - 3).map(|i| &base[i..i + 3]).collect();
        for secret in &secrets {
            let raw = format!("https://u:{secret}@akou.example.invalid/api");
            let r = report(Role::Backup, &[("TRANSCRIPTION_URL", &raw, "env")]);
            for cmd in [
                &["show"][..],
                &["show", "--json"][..],
                &["show", "--all"][..],
                &["migrate"][..],
                &["check"][..],
            ] {
                let (_, out, err) = call_real(&r, cmd);
                let combined = format!(
                    "{out}
{err}"
                );
                for piece in &base_pieces {
                    if secret.contains(piece) {
                        assert!(
                            !combined.contains(piece),
                            "cmd={cmd:?} secret={secret:?} leaked {piece:?}:
{combined}"
                        );
                    }
                }
            }
        }
    }

    fn call_real(r: &Report, words: &[&str]) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
        let code = run(&args(words), r, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).expect("utf-8 stdout"),
            String::from_utf8(err).expect("utf-8 stderr"),
        )
    }

    #[test]
    fn migrate_escapes_line_breaks_in_redacted_url_comment() {
        for (label, sep) in [
            ("lf", "\n"),
            ("cr", "\r"),
            ("u0085", "\u{0085}"),
            ("u2028", "\u{2028}"),
        ] {
            let raw = format!("https://u:p@host.example/api{sep}VIEWER_PORT=9000{sep}#");
            let r = report(Role::Backup, &[("TRANSCRIPTION_URL", &raw, "env")]);
            let (_, out, _) = call_real(&r, &["migrate"]);
            for line in out.split('\n') {
                assert!(
                    !line.trim_start().starts_with("VIEWER_PORT=9000"),
                    "{label}: line break escaped the comment into an active setting:\n{out}"
                );
            }
            assert!(
                !out.contains('\r'),
                "{label}: raw CR remained in migrate output:\n{out:?}"
            );
            assert!(
                !out.contains('\u{0085}'),
                "{label}: raw U+0085 remained in migrate output:\n{out:?}"
            );
            assert!(
                !out.contains('\u{2028}'),
                "{label}: raw U+2028 remained in migrate output:\n{out:?}"
            );
        }
    }

    #[test]
    fn non_http_url_with_at_sign_is_hidden_while_http_case_insensitive_redacts() {
        for raw in [
            "ftp://u:qx7z9v@host.example/path",
            "socks5://u:qx7z9v@host.example:1080",
            "custom://u:qx7z9v@host.example/api",
        ] {
            let r = report(Role::Backup, &[("TRANSCRIPTION_URL", raw, "env")]);
            let (_, out, _) = call_real(&r, &["show", "--json"]);
            let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
            let row = parsed["settings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == "TRANSCRIPTION_URL")
                .unwrap();
            assert_eq!(
                row["value"],
                serde_json::Value::Null,
                "non-http(s) URL {raw:?} with @ must be hidden, got {row}"
            );
            assert_eq!(row["redacted"], true);
        }
        for (raw, expected) in [
            (
                "HTTP://u:qx7z9v@host.example/api",
                "HTTP://host.example/api",
            ),
            (
                "  HTTPS://u:qx7z9v@host.example/api",
                "HTTPS://host.example/api",
            ),
        ] {
            let r = report(Role::Backup, &[("TRANSCRIPTION_URL", raw, "env")]);
            let (_, out, _) = call_real(&r, &["show", "--json"]);
            let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
            let row = parsed["settings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == "TRANSCRIPTION_URL")
                .unwrap();
            assert_eq!(
                row["value"], expected,
                "http(s) URL {raw:?} should redact userinfo"
            );
            assert_eq!(row["redacted"], true);
        }
    }
}
