use super::*;
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

pub(super) async fn file(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params((reference, key)): Params<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    launch(&app, &user, &headers, &reference, &key, false).await
}
pub(super) async fn folder(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params((reference, key)): Params<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    launch(&app, &user, &headers, &reference, &key, true).await
}

// The template is a shell command, as in 9.x. Each filled-in value is quoted
// for the quoting context the template gives it, so an archive filename is
// always data, never shell syntax, whether the operator wrote %PATH%, "%PATH%"
// or '%PATH%'. A bare placeholder gets exactly 9.x's shlex.quote word.
// Substitution is single-pass, so a name that spells a placeholder is not
// expanded again.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Shell {
    Posix,
    Cmd,
}
#[derive(Clone, Copy, PartialEq, Debug)]
enum Quote {
    Bare,
    Double,
    Single,
}
#[derive(Debug, PartialEq)]
enum Refused {
    // The file name holds a character the command line cannot carry.
    Name,
    // The template puts a placeholder where no quoting keeps a value inert.
    Template,
}

// Follows the shell's quoting state through the template's own text.
struct Scan {
    shell: Shell,
    quote: Quote,
    // A backslash (sh) or caret (cmd) waits to escape the next character.
    escaped: bool,
    // The last character was an unescaped `$` outside single quotes.
    dollar: bool,
    // The next character starts a word, so `#` would start a comment.
    word_start: bool,
    less: bool,
    // After `$(`, `${`, a backtick, a comment or a here-document, nesting
    // decides how a value is read; every later placeholder is refused rather
    // than guessed.
    nested: bool,
}

impl Scan {
    fn new(shell: Shell) -> Self {
        Self {
            shell,
            quote: Quote::Bare,
            escaped: false,
            dollar: false,
            word_start: true,
            less: false,
            nested: false,
        }
    }

    fn text(&mut self, text: &str) {
        for c in text.chars() {
            match self.shell {
                Shell::Posix => self.posix(c),
                Shell::Cmd => self.cmd(c),
            }
        }
    }

    fn posix(&mut self, c: char) {
        let dollar = std::mem::take(&mut self.dollar);
        let less = std::mem::take(&mut self.less);
        if std::mem::take(&mut self.escaped) {
            self.word_start = false;
            return;
        }
        match (self.quote, c) {
            (Quote::Single, '\'') => self.quote = Quote::Bare,
            (Quote::Single, _) => {}
            (_, '\\') => self.escaped = true,
            (_, '`') => self.nested = true,
            (_, '(' | '{' | '[') if dollar => self.nested = true,
            (_, '$') => self.dollar = true,
            (Quote::Double, '"') => self.quote = Quote::Bare,
            (Quote::Double, _) => {}
            (Quote::Bare, '\'') => self.quote = Quote::Single,
            (Quote::Bare, '"') => self.quote = Quote::Double,
            (Quote::Bare, '#') if self.word_start => self.nested = true,
            (Quote::Bare, '<') if less => self.nested = true,
            (Quote::Bare, '<') => self.less = true,
            _ => {}
        }
        self.word_start = self.quote == Quote::Bare && (c.is_whitespace() || ";&|()<>".contains(c));
    }

    fn cmd(&mut self, c: char) {
        if std::mem::take(&mut self.escaped) {
            return;
        }
        match (self.quote, c) {
            (Quote::Bare, '^') => self.escaped = true,
            (Quote::Bare, '"') => self.quote = Quote::Double,
            (Quote::Double, '"') => self.quote = Quote::Bare,
            _ => {}
        }
    }

    fn quote(&mut self, value: &str) -> std::result::Result<String, Refused> {
        if self.nested || self.escaped || self.dollar {
            return Err(Refused::Template);
        }
        self.word_start = false;
        self.less = false;
        if self.shell == Shell::Cmd {
            // cmd.exe expands %NAME% even inside quotes and has no escape for
            // it, and a quote or a line break would end the word or the
            // command. With those refused, everything else is literal inside
            // double quotes: & | < > ^ ( ) cannot act there.
            if value.contains(['%', '"', '\r', '\n']) {
                return Err(Refused::Name);
            }
            return Ok(match self.quote {
                Quote::Double => value.into(),
                _ => format!("\"{value}\""),
            });
        }
        Ok(match self.quote {
            Quote::Bare => shlex(value),
            // Inside "...", only \ $ ` and " still act; escape each of them.
            Quote::Double => value.chars().fold(String::new(), |mut out, c| {
                if matches!(c, '\\' | '$' | '`' | '"') {
                    out.push('\\');
                }
                out.push(c);
                out
            }),
            // Inside '...', nothing acts but the closing quote: close, add an
            // escaped quote, reopen.
            Quote::Single => value.replace('\'', r"'\''"),
        })
    }
}

// Python's shlex.quote.
fn shlex(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./_-".contains(&b))
    {
        return value.into();
    }
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

fn render(template: &str, path: &Path) -> std::result::Result<String, Refused> {
    render_for(
        if cfg!(windows) {
            Shell::Cmd
        } else {
            Shell::Posix
        },
        template,
        path,
    )
}

fn render_for(shell: Shell, template: &str, path: &Path) -> std::result::Result<String, Refused> {
    let mut scan = Scan::new(shell);
    let mut rest = template;
    let mut result = String::new();
    while let Some((prefix, suffix)) = rest.split_once('%') {
        scan.text(prefix);
        result.push_str(prefix);
        if let Some((name, tail)) = suffix.split_once('%') {
            let value = match name.to_ascii_uppercase().as_str() {
                "PATH" => Some(path.to_str()),
                "DIR" => Some(path.parent().and_then(Path::to_str)),
                "FILENAME" => Some(path.file_name().and_then(|n| n.to_str())),
                _ => None,
            };
            if let Some(value) = value {
                result.push_str(&scan.quote(value.ok_or(Refused::Name)?)?);
                rest = tail;
                continue;
            }
        }
        scan.text("%");
        result.push('%');
        rest = suffix;
    }
    scan.text(rest);
    result.push_str(rest);
    Ok(result)
}

// Hygiene, not a boundary: the command runs as the operator. The archive's own
// credentials stay out of an environment a desktop opener has no use for.
fn secret(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_uppercase();
    [
        "PASSWORD",
        "SECRET",
        "TOKEN",
        "API_HASH",
        "PRIVATE_KEY",
        "DATABASE_URL",
        "WEBHOOK",
        "TELEGRAM_PHONE",
    ]
    .iter()
    .any(|word| name.contains(word))
}

fn shell(command: &str) -> Command {
    #[cfg(windows)]
    {
        let comspec = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
        let mut shell = Command::new(comspec);
        shell.raw_arg(format!("/c \"{command}\""));
        shell
    }
    #[cfg(not(windows))]
    {
        let mut shell = Command::new("/bin/sh");
        shell.arg("-c").arg(command);
        // Its own process group: a viewer app keeps running when the server
        // gets a terminal signal.
        shell.process_group(0);
        shell
    }
}

fn failed() -> Error {
    Error(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!("Command failed to start"),
    )
}
async fn launch(
    app: &App,
    user: &Principal,
    headers: &HeaderMap,
    reference: &str,
    key: &str,
    folder: bool,
) -> Result<Json<Value>> {
    let chat = app.chat(user, reference).await?;
    if user.role != "master"
        || headers
            .get("x-viewer-only")
            .is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(b"true"))
    {
        return Err(forbidden("Admin access required"));
    }
    let template = if folder {
        &app.options.open_path
    } else {
        &app.options.open_file
    };
    let template = template
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| missing("Not configured"))?;
    let root = app.download_root(user)?;
    let row = app.row(&chat, key).await?;
    let path = files::resolve(root, row.path.as_deref(), chat.id, async |path: &Path| {
        app.owns(&chat, root, path).await
    })
    .await
    .ok_or_else(no_file)?;
    if !folder && matches!(files::inline(&path), None | Some("application/x-tgsticker")) {
        return Err(Error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!("File type cannot be opened"),
        ));
    }
    let rendered = render(template, &path).map_err(|refused| match refused {
        Refused::Name => Error(
            StatusCode::BAD_REQUEST,
            json!("File name cannot be passed to the command"),
        ),
        Refused::Template => Error(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!(
                "The command puts a placeholder where a file name cannot be quoted: \
                 after $(, ${, a backtick, a comment or a here-document, or right after $ or \\"
            ),
        ),
    })?;
    let mut command = shell(&rendered);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (name, _) in std::env::vars_os() {
        if secret(&name) {
            command.env_remove(name);
        }
    }
    let mut child = command.spawn().map_err(|_| failed())?;
    match timeout(Duration::from_millis(500), child.wait()).await {
        Ok(Ok(status)) if !status.success() => {
            return Err(Error(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!(format!(
                    "Command exited with status {}",
                    status.code().unwrap_or(-1)
                )),
            ));
        }
        Ok(Err(_)) => return Err(failed()),
        Err(_) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
        _ => {}
    }
    Ok(Json(json!({"ok":true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn placeholder_values_are_never_expanded_recursively() {
        let path = Path::new("/dir/a %DIR% %PATH%.jpg");
        assert_eq!(
            render("open %filename%", path).as_deref(),
            Ok("open 'a %DIR% %PATH%.jpg'")
        );
    }
    #[test]
    fn a_bare_placeholder_is_the_9x_shlex_word() {
        let path = Path::new("/media/7/it's $(x).jpg");
        assert_eq!(
            render_for(Shell::Posix, "LANG=C open %Path% %unknown% %DIR%", path).as_deref(),
            Ok(r#"LANG=C open '/media/7/it'"'"'s $(x).jpg' %unknown% /media/7"#)
        );
        let plain = Path::new("/media/7/a.jpg");
        for (template, rendered) in [
            ("open %PATH%", "open /media/7/a.jpg"),
            ("open -R %PATH%", "open -R /media/7/a.jpg"),
            ("xdg-open %DIR%", "xdg-open /media/7"),
            ("cd %DIR% && open %FILENAME%", "cd /media/7 && open a.jpg"),
        ] {
            assert_eq!(
                render_for(Shell::Posix, template, plain).as_deref(),
                Ok(rendered)
            );
        }
        assert_eq!(shlex(""), "''");
    }

    // Every way a file name could carry shell syntax, alone and together.
    #[cfg(unix)]
    const HOSTILE: &[&str] = &[
        "$(touch PWNED)",
        "`touch PWNED`",
        "a\"b;touch PWNED;\"",
        "a'b;touch PWNED;'",
        "a\\'; touch PWNED; '",
        "a\\\"; touch PWNED; \"",
        "x;touch PWNED",
        "x\ntouch PWNED",
        "two  spaces $HOME ${HOME} \\",
        "'\"$(touch PWNED)\"' \\`touch PWNED\\` \\",
    ];

    #[cfg(unix)]
    #[test]
    fn a_file_name_stays_data_in_every_quoting_context() {
        for name in HOSTILE {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            let full = path.to_str().unwrap();
            let parent = dir.path().to_str().unwrap();
            for (template, expected) in [
                ("printf %s %PATH% > out", full.to_string()),
                ("printf %s \"%PATH%\" > out", full.to_string()),
                ("printf %s '%PATH%' > out", full.to_string()),
                (
                    "printf %s x\"%DIR%\"/'%FILENAME%'%FILENAME%\"y\" > out",
                    format!("x{parent}/{name}{name}y"),
                ),
                ("printf %s \"a'%FILENAME%'b\" > out", format!("a'{name}'b")),
                (
                    "printf %s 'a\"%FILENAME%\"b' > out",
                    format!("a\"{name}\"b"),
                ),
            ] {
                let command = render_for(Shell::Posix, template, &path).unwrap();
                let status = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(&command)
                    .current_dir(dir.path())
                    .status()
                    .unwrap();
                assert!(status.success(), "{template} {name:?}");
                assert!(!dir.path().join("PWNED").exists(), "{template} {name:?}");
                assert_eq!(
                    std::fs::read_to_string(dir.path().join("out")).unwrap(),
                    expected,
                    "{template} {name:?}"
                );
            }
        }
    }

    #[test]
    fn a_placeholder_the_shell_would_reparse_is_refused() {
        let path = Path::new("/media/7/a.jpg");
        for template in [
            "open \"$(dirname %PATH%)\"",
            "open $(dirname %PATH%)",
            "open `dirname %PATH%`",
            "open \"${X:-%PATH%}\"",
            "open %PATH% # %PATH%",
            "cat <<E\n%PATH%\nE",
            "open \\%PATH%",
            "open \"\\%PATH%\"",
            "open $%PATH%",
            "open \"$%PATH%\"",
        ] {
            assert_eq!(
                render_for(Shell::Posix, template, path),
                Err(Refused::Template),
                "{template}"
            );
        }
        // What stays allowed: those constructs before nothing, or quoted.
        for template in [
            "open %PATH%; echo $(date)",
            "open '$(x) `y` # %PATH%'",
            "open a#b %PATH%",
            "open '\\'%PATH%",
            "open '$'%PATH%",
        ] {
            assert!(
                render_for(Shell::Posix, template, path).is_ok(),
                "{template}"
            );
        }
    }

    #[test]
    fn cmd_quotes_by_context_and_refuses_what_it_cannot_carry() {
        let path = Path::new(r"C:\media\7\a & b^(c).jpg");
        for (template, rendered) in [
            (
                "cmd /c start \"\" %PATH%",
                r#"cmd /c start "" "C:\media\7\a & b^(c).jpg""#,
            ),
            (
                r#""C:\Program Files\IrfanView\i_view64.exe" %PATH%"#,
                r#""C:\Program Files\IrfanView\i_view64.exe" "C:\media\7\a & b^(c).jpg""#,
            ),
            (
                "explorer.exe /select,%PATH%",
                r#"explorer.exe /select,"C:\media\7\a & b^(c).jpg""#,
            ),
            // Already inside quotes: the value goes in as is, still quoted.
            (
                "start \"\" \"%PATH%\"",
                r#"start "" "C:\media\7\a & b^(c).jpg""#,
            ),
            ("x ^^ %PATH%", r#"x ^^ "C:\media\7\a & b^(c).jpg""#),
        ] {
            assert_eq!(
                render_for(Shell::Cmd, template, path).as_deref(),
                Ok(rendered),
                "{template}"
            );
        }
        assert_eq!(
            render_for(Shell::Cmd, "x ^%PATH%", path),
            Err(Refused::Template)
        );
        for name in [
            r"C:\m\100%.jpg",
            "C:\\m\\a\"b.jpg",
            "C:\\m\\a\nb.jpg",
            "C:\\m\\a\rb.jpg",
        ] {
            assert_eq!(
                render_for(Shell::Cmd, "open %PATH%", Path::new(name)),
                Err(Refused::Name),
                "{name:?}"
            );
        }
    }
    #[test]
    fn secret_looking_names_are_dropped() {
        for name in [
            "VIEWER_PASSWORD",
            "bot_token",
            "DATABASE_URL",
            "TELEGRAM_PHONE",
        ] {
            assert!(secret(name.as_ref()), "{name}");
        }
        for name in ["PATH", "HOME", "DISPLAY", "LANG"] {
            assert!(!secret(name.as_ref()), "{name}");
        }
    }
}
