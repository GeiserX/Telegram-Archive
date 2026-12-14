use super::*;
use std::{process::Stdio, time::Duration};
mod shape;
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

// The template is a shell command, as in 9.x: /bin/sh -c on Unix, cmd.exe on
// Windows. An archive value never becomes text of that command. The values
// travel in the child's environment as TA_OPEN_PATH, TA_OPEN_DIR and
// TA_OPEN_FILENAME, and each placeholder becomes a reference to its variable,
// quoted for the context the template gives it. The shell expands the
// reference after it has parsed the command, so the value stays data whatever
// it holds. If the context is misjudged, the value may be split into words or
// not expanded at all, but the shell never runs it.
//
// That is the guarantee. A program the template starts can still read its
// arguments as code (sh -c, osascript -e, eval, a pipe into a shell). The
// template is the operator's own code, so shape.rs only lints it: it refuses
// the common shapes of that mistake and does not catch them all. A script of
// the operator's own can read the TA_OPEN_* variables for anything else.
const VARS: [(&str, &str); 3] = [
    ("PATH", "TA_OPEN_PATH"),
    ("DIR", "TA_OPEN_DIR"),
    ("FILENAME", "TA_OPEN_FILENAME"),
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Shell {
    Posix,
    Cmd,
}
const NATIVE: Shell = if cfg!(windows) {
    Shell::Cmd
} else {
    Shell::Posix
};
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
    // The template puts a placeholder where the shell reads it as code.
    Template,
    // The lint in shape.rs found a common way to run the file name.
    Shape(&'static str),
}

impl Refused {
    fn response(&self) -> Error {
        match self {
            Refused::Name => Error(
                StatusCode::BAD_REQUEST,
                json!("File name cannot be passed to the command"),
            ),
            refused => Error(StatusCode::INTERNAL_SERVER_ERROR, json!(refused.reason())),
        }
    }
    fn reason(&self) -> String {
        match self {
            Refused::Name => "File name cannot be passed to the command".into(),
            Refused::Template => "The command puts a placeholder where the shell reads it as \
                code: after $(, ${, $', ((, a backtick, a comment or a here-document, or right \
                after $ or \\"
                .into(),
            Refused::Shape(why) => format!(
                "The command has {why}. Pass a placeholder as a plain file argument, such as \
                 open %PATH% or \"%DIR%/x\". To build anything else from a file name, call a \
                 script of your own that reads TA_OPEN_PATH, TA_OPEN_DIR or TA_OPEN_FILENAME"
            ),
        }
    }
}

/// Logs, once at startup, a configured template that every click would refuse.
pub(super) fn check(options: &Options) {
    for (setting, template) in [
        ("MEDIA_OPEN_CMD", &options.open_file),
        ("MEDIA_OPEN_PATH_CMD", &options.open_path),
    ] {
        if let Some(Err(refused)) = template.as_deref().map(|t| render_for(NATIVE, t)) {
            eprintln!("{setting} is refused: {}", refused.reason());
        }
    }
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
    // The last character was a bare `(`, so another one opens `((`.
    paren: bool,
    // dollar, less, paren and word_start before a backslash: a backslash and
    // newline vanish, and the state before them carries on.
    held: (bool, bool, bool, bool),
    // After `$(`, `${`, `$'`, `((`, a backtick, a comment or a here-document,
    // nesting decides how a value is read; every later placeholder is refused
    // rather than guessed.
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
            paren: false,
            held: (false, false, false, true),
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
        let paren = std::mem::take(&mut self.paren);
        if std::mem::take(&mut self.escaped) {
            if c == '\n' {
                (self.dollar, self.less, self.paren, self.word_start) = self.held;
            } else {
                self.word_start = false;
            }
            return;
        }
        match (self.quote, c) {
            (Quote::Single, '\'') => self.quote = Quote::Bare,
            (Quote::Single, _) => {}
            (_, '\\') => {
                self.escaped = true;
                self.held = (dollar, less, paren, self.word_start);
            }
            (_, '`') => self.nested = true,
            (_, '(' | '{' | '[') if dollar => self.nested = true,
            (_, '$') => self.dollar = true,
            (Quote::Double, '"') => self.quote = Quote::Bare,
            (Quote::Double, _) => {}
            // $'...' has escapes of its own.
            (Quote::Bare, '\'') if dollar => {
                self.nested = true;
                self.quote = Quote::Single;
            }
            (Quote::Bare, '\'') => self.quote = Quote::Single,
            (Quote::Bare, '"') => self.quote = Quote::Double,
            (Quote::Bare, '#') if self.word_start => self.nested = true,
            (Quote::Bare, '<') if less => self.nested = true,
            (Quote::Bare, '<') => self.less = true,
            // bash evaluates a variable's text inside (( )) as arithmetic,
            // which can run a command.
            (Quote::Bare, '(') if paren => self.nested = true,
            (Quote::Bare, '(') => self.paren = true,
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

    // The reference to `var` that fits the current context.
    fn reference(&mut self, var: &str) -> std::result::Result<String, Refused> {
        if self.nested || self.escaped || self.dollar {
            return Err(Refused::Template);
        }
        self.word_start = false;
        self.less = false;
        self.paren = false;
        Ok(match (self.shell, self.quote) {
            // One word, as 9.x's shlex.quote gave.
            (Shell::Posix, Quote::Bare) => format!("\"${{{var}}}\""),
            (Shell::Posix, Quote::Double) => format!("${{{var}}}"),
            // Close the single quotes, expand in double quotes, reopen.
            (Shell::Posix, Quote::Single) => format!("'\"${{{var}}}\"'"),
            // cmd /v:on expands !NAME! after it has split the line into
            // commands, so & | < > ^ ( ) % in the value are not syntax.
            // %NAME% is expanded before that and is never used for a value.
            (Shell::Cmd, Quote::Double) => format!("!{var}!"),
            (Shell::Cmd, _) => format!("\"!{var}!\""),
        })
    }
}

// The command text for a template the lint does not refuse.
fn render_for(shell: Shell, template: &str) -> std::result::Result<String, Refused> {
    if let Some(why) = shape::refusal(shell, template) {
        return Err(Refused::Shape(why));
    }
    substitute(shell, template)
}

// The template with each placeholder replaced by its variable reference.
// Substitution is single-pass.
fn substitute(shell: Shell, template: &str) -> std::result::Result<String, Refused> {
    let mut scan = Scan::new(shell);
    let mut rest = template;
    let mut result = String::new();
    while let Some((prefix, suffix)) = rest.split_once('%') {
        scan.text(prefix);
        result.push_str(prefix);
        if let Some((name, tail)) = suffix.split_once('%')
            && let Some((_, var)) = VARS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            result.push_str(&scan.reference(var)?);
            rest = tail;
            continue;
        }
        scan.text("%");
        result.push('%');
        rest = suffix;
    }
    scan.text(rest);
    result.push_str(rest);
    Ok(result)
}

// The values for the child's environment.
fn values(
    shell: Shell,
    path: &Path,
) -> std::result::Result<[(&'static str, std::ffi::OsString); 3], Refused> {
    let mut values = [
        (VARS[0].1, path.as_os_str().to_owned()),
        (
            VARS[1].1,
            path.parent()
                .unwrap_or(Path::new(""))
                .as_os_str()
                .to_owned(),
        ),
        (VARS[2].1, path.file_name().unwrap_or_default().to_owned()),
    ];
    if shell == Shell::Cmd {
        for (_, value) in &mut values {
            let text = value.to_string_lossy();
            // A quote or a line break would end the word or the command line
            // a Windows program parses. Neither occurs in a Windows file name.
            if text.contains(['"', '\r', '\n']) {
                return Err(Refused::Name);
            }
            // A Windows program reads \" as a literal quote, so a drive root
            // such as C:\ inside "..." would swallow the closing quote. C:\.
            // is the same folder.
            if text.ends_with('\\') {
                value.push(".");
            }
        }
    }
    Ok(values)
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

// The process for `template` on `path`, not yet started.
fn prepare(
    shell: Shell,
    template: &str,
    path: &Path,
) -> std::result::Result<std::process::Command, Refused> {
    command(shell, render_for(shell, template)?, path)
}

// The process for an already rendered command on `path`.
fn command(
    shell: Shell,
    rendered: String,
    path: &Path,
) -> std::result::Result<std::process::Command, Refused> {
    let mut command = match shell {
        Shell::Cmd => {
            let comspec = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
            let mut command = std::process::Command::new(comspec);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                // /d skips AutoRun commands; /v:on turns on !NAME! expansion.
                command.raw_arg(format!("/d /v:on /c \"{rendered}\""));
            }
            #[cfg(not(windows))]
            command.args(["/d", "/v:on", "/c", rendered.as_str()]);
            command
        }
        Shell::Posix => {
            let mut command = std::process::Command::new("/bin/sh");
            command.arg("-c").arg(rendered);
            // Its own process group: a viewer app keeps running when the
            // server gets a terminal signal.
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            command
        }
    };
    for (name, _) in std::env::vars_os() {
        if secret(&name) {
            command.env_remove(name);
        }
    }
    command.envs(values(shell, path)?);
    Ok(command)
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
    let path = files::resolve(&root, row.path.as_deref(), chat.id, async |path: &Path| {
        app.owns(&chat, &root, path).await
    })
    .await
    .ok_or_else(no_file)?;
    if !folder && matches!(files::inline(&path), None | Some("application/x-tgsticker")) {
        return Err(Error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!("File type cannot be opened"),
        ));
    }
    let mut command = Command::from(prepare(NATIVE, template, &path).map_err(|r| r.response())?);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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

    #[test]
    fn each_placeholder_becomes_a_reference_for_its_context() {
        for (template, rendered) in [
            ("open %PATH%", r#"open "${TA_OPEN_PATH}""#),
            ("open -R %Path%", r#"open -R "${TA_OPEN_PATH}""#),
            (
                "cd %DIR% && open %filename%",
                r#"cd "${TA_OPEN_DIR}" && open "${TA_OPEN_FILENAME}""#,
            ),
            ("open \"%DIR%/x\"", r#"open "${TA_OPEN_DIR}/x""#),
            ("open '%DIR%/x'", r#"open ''"${TA_OPEN_DIR}"'/x'"#),
            // Unknown names stay as written, as in 9.x.
            (
                "LANG=C open %unknown% %PATH%",
                r#"LANG=C open %unknown% "${TA_OPEN_PATH}""#,
            ),
        ] {
            assert_eq!(
                render_for(Shell::Posix, template).as_deref(),
                Ok(rendered),
                "{template}"
            );
        }
    }

    // A file name and a folder name that each try every way out of a word.
    #[cfg(unix)]
    const HOSTILE: &[&str] = &[
        ";touch MARK",
        "$(touch MARK)",
        "`touch MARK`",
        "touch MARK",
        "a[$(touch MARK)]",
        "'",
        "\"",
        "\\",
        "x\ntouch MARK",
        "a\"b;touch MARK;\"",
        "a'b;touch MARK;'",
        "a\\'; touch MARK; '",
        "\\'$(touch MARK)'",
        "x\\\n$(touch MARK)",
        "$'\\''$(touch MARK)",
        "two  spaces $HOME ${HOME} \\",
        "'\"$(touch MARK)\"' \\`touch MARK\\` \\",
        "%PATH%$(touch MARK)!x!",
        // For a value pasted into AppleScript or Python program text.
        "\" & do shell script \"touch MARK\" & \"",
        "\"; import os; os.system(\"touch MARK\"); \"",
        // A name that reads as options to the program that gets it.
        "-rf --help",
    ];

    // Runs the command the viewer would start for `template` on `path`, in
    // `cwd`. None when the template is refused.
    #[cfg(unix)]
    fn run(template: &str, path: &Path, cwd: &Path) -> Option<std::process::ExitStatus> {
        Some(wait(
            prepare(Shell::Posix, template, path).ok()?,
            cwd,
            template,
        ))
    }

    #[cfg(unix)]
    fn wait(
        mut command: std::process::Command,
        cwd: &Path,
        template: &str,
    ) -> std::process::ExitStatus {
        let mut child = command
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..1000 {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = child.kill();
        panic!("{template:?} did not finish");
    }

    // The second layer on its own: whatever the shape rule lets through, the
    // substituted reference keeps the value data in every quoting context.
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
                ("cd %DIR% && printf %s %FILENAME% > out", name.to_string()),
            ] {
                let rendered = substitute(Shell::Posix, template).unwrap();
                let status = wait(
                    command(Shell::Posix, rendered, &path).unwrap(),
                    dir.path(),
                    template,
                );
                assert!(status.success(), "{template} {name:?}");
                assert!(!dir.path().join("MARK").exists(), "{template} {name:?}");
                assert_eq!(
                    std::fs::read_to_string(dir.path().join("out")).unwrap(),
                    expected,
                    "{template} {name:?}"
                );
            }
        }
    }

    // xorshift64: a fixed seed gives the same templates on every run.
    #[cfg(unix)]
    struct Rng(u64);
    #[cfg(unix)]
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    // The templates of the round-3 review, which broke the quoting scanner.
    #[cfg(unix)]
    const REVIEWED: &[&str] = &[
        "printf %s $'\\'' %FILENAME%",
        "printf %s $'%FILENAME%'",
        "sh -c 'printf %s %FILENAME%'",
        "eval \"printf %s %PATH%\"",
        "echo $\\\n(printf %s %FILENAME%)",
        "printf %s $\\\n%FILENAME%",
        "cat <\\\n<E\n%FILENAME%\nE",
        "printf %s $[%FILENAME%]",
        "[[ %FILENAME% -eq 1 ]]",
        "declare %FILENAME%=1",
        "read %FILENAME%",
        "(( %FILENAME% ))",
        // Round four: programs that read their arguments as code.
        "osascript -e 'return \"%FILENAME%\"'",
        "python3 -c 'x=\"%FILENAME%\"'",
        "perl -e 'system(\"echo %FILENAME%\")'",
        "awk 'BEGIN { system(\"echo %FILENAME%\") }'",
        "printf %s %FILENAME% | sh 2>/dev/null",
        "printf %s %FILENAME% | sh>/dev/null",
        "fish --command \"printf %s %PATH%\"",
        "pwsh -Command \"Start-Process -f %PATH%\"",
        "%COMSPEC% /c \"printf %s %PATH%\"",
        "trap \"echo %FILENAME%\" EXIT",
        "a[%FILENAME%]=1",
        "alias f=\"echo %FILENAME%\"",
        "shopt -s expand_aliases\nalias f=\"echo %FILENAME%\"\nf",
        "e\\val \"echo %FILENAME%\"",
        "s\\h -c 'echo %FILENAME%'",
        "printf %s %FILENAME% | xargs echo",
        "eval %FILENAME%",
        "sh -c %FILENAME%",
        "bash -lc %FILENAME%",
        "nice -n 10 eval %FILENAME%",
        "env X=1 %PATH%",
        // Round five: quoting, line joins, attached options, a redirection
        // in front of the program.
        "sh '-c' %FILENAME%",
        "sh \\-c %FILENAME%",
        "sh -c \\\n %FILENAME%",
        "\\\n eval %FILENAME%",
        "ev\\\nal %FILENAME%",
        "perl -e%FILENAME%",
        "perl '-e'%FILENAME%",
        "2>/dev/null eval %FILENAME%",
        ">x eval %FILENAME%",
        "2\\\n>/dev/null eval %FILENAME%",
    ];

    // Template pieces: quotes of every kind, line continuations, command
    // substitutions, here-documents, arithmetic, separators and placeholders.
    #[cfg(unix)]
    const PIECES: &[&str] = &[
        "printf %s ",
        "echo ",
        "true ",
        ": ",
        "x=",
        " ",
        " ",
        "'",
        "'",
        "\"",
        "\"",
        "$'",
        "$\"",
        "\\\n",
        "\\",
        "$",
        "$(",
        "${",
        "$[",
        "$((",
        "(",
        ")",
        "((",
        "))",
        "`",
        ";",
        " && ",
        " || ",
        " | ",
        "<<E\n",
        "\nE\n",
        "<<'E'\n",
        "#",
        "{ ",
        " }",
        "}",
        "=",
        "%PATH%",
        "%DIR%",
        "%FILENAME%",
        "%PATH%",
        "%FILENAME%",
        "%FILENAME%",
        "\n",
        "a",
        "[[ ",
        " ]]",
        " -eq 1",
        "read ",
        "case x in *) ",
        ";; esac",
        "cd %DIR% && ",
        "for f in ",
        "; do printf %s \"$f\"; done",
        "eval ",
        "sh -c ",
        "-",
        ":-",
        "\\'",
        "trap ",
        "alias ",
        "osascript -e ",
        "python3 -c ",
        "perl -e ",
        "awk ",
        "a[",
        "]",
        " 2>/dev/null",
        " >/dev/null",
        " | xargs ",
        "fish --command ",
        "pwsh -Command ",
        "%COMSPEC% /c ",
        " | sh",
        "exec ",
        "env ",
    ];

    #[cfg(unix)]
    #[test]
    fn no_template_runs_a_file_name() {
        let mut rng = Rng(0x5EED_0F0E_0A11_7A9C);
        let mut templates: Vec<String> = REVIEWED.iter().map(|t| t.to_string()).collect();
        while templates.len() < 2000 {
            let pieces = 1 + rng.below(12);
            let mut template: String = (0..pieces)
                .map(|_| PIECES[rng.below(PIECES.len())])
                .collect();
            if shape::placeholders(&template).is_empty() {
                template.push_str(["%PATH%", "%DIR%", "%FILENAME%"][rng.below(3)]);
            }
            templates.push(template);
        }
        // A template without a placeholder tests nothing.
        for template in &templates {
            assert!(
                !shape::placeholders(template).is_empty(),
                "{template:?} has no placeholder"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let (mut ran, mut refused) = (0, 0);
        // The folder name is hostile too, for %DIR% and %PATH%.
        let parent = dir.path().join("p;$(touch MARK)`touch MARK`'\"");
        std::fs::create_dir_all(&parent).unwrap();
        for name in HOSTILE {
            let path = parent.join(name);
            for template in &templates {
                match run(template, &path, dir.path()) {
                    Some(_) => ran += 1,
                    None => refused += 1,
                }
                for place in [dir.path(), parent.as_path()] {
                    assert!(
                        !place.join("MARK").exists(),
                        "{template:?} ran part of {path:?}"
                    );
                }
            }
        }
        eprintln!(
            "no_template_runs_a_file_name: {} templates, {} runs: {ran} accepted ({}%), \
             {refused} refused ({}%)",
            templates.len(),
            ran + refused,
            ran * 100 / (ran + refused),
            refused * 100 / (ran + refused),
        );
        assert!(ran > 2000, "{ran} runs");
    }

    // The second layer on its own: the scanner still refuses a reference
    // where the shell would read it as code.
    #[test]
    fn a_placeholder_the_shell_would_reparse_is_refused() {
        for template in [
            "open \"$(dirname %PATH%)\"",
            "open $(dirname %PATH%)",
            "open `dirname %PATH%`",
            "open \"${X:-%PATH%}\"",
            "open $[%PATH%]",
            "echo $((%PATH%))",
            "(( %PATH% ))",
            "open %PATH% # %PATH%",
            "cat <<E\n%PATH%\nE",
            "cat <\\\n<E\n%PATH%\nE",
            "open \\%PATH%",
            "open \"\\%PATH%\"",
            "open $%PATH%",
            "open $\\\n%PATH%",
            "echo $\\\n(printf %s %PATH%)",
            "open \"$%PATH%\"",
            "printf %s $'%FILENAME%'",
            "printf %s $'\\'' %FILENAME%",
        ] {
            assert_eq!(
                substitute(Shell::Posix, template),
                Err(Refused::Template),
                "{template:?}"
            );
        }
        // What stays allowed: those constructs before nothing, or quoted.
        for template in [
            "open %PATH%; echo $(date)",
            "open '$(x) `y` # %PATH%'",
            "open a#b %PATH%",
            "open '\\'%PATH%",
            "open '$'%PATH%",
            "open \\\n%PATH%",
            "( cd %DIR% && open %FILENAME% )",
        ] {
            assert!(substitute(Shell::Posix, template).is_ok(), "{template:?}");
        }
    }

    #[test]
    fn the_lint_refuses_common_ways_to_run_a_file_name() {
        let refused =
            |shell, template| matches!(render_for(shell, template), Err(Refused::Shape(_)));
        for template in [
            // Program text in one word, whatever program reads it.
            "osascript -e 'return \"%FILENAME%\"'",
            "osascript -e 'tell application \"Finder\" to reveal POSIX file \"%PATH%\"'",
            "python3 -c 'x=\"%FILENAME%\"'",
            "perl -e 'system(\"echo %FILENAME%\")'",
            "awk 'BEGIN { system(\"echo %FILENAME%\") }'",
            "sh -c 'open %FILENAME%'",
            "/bin/bash -lc \"open %PATH%\"",
            "fish --command \"open %PATH%\"",
            "trap \"echo %FILENAME%\" EXIT",
            "alias f=\"echo %FILENAME%\"",
            "e\\val \"echo %FILENAME%\"",
            "s\\h -c 'echo %FILENAME%'",
            "eval \"open %PATH%\"",
            "ssh host \"open %PATH%\"",
            "a[%FILENAME%]=1",
            "x=\"%FILENAME%\"",
            "open \"%PATH% x\"",
            "open %PATH%*",
            "open ~%FILENAME%",
            // Pipes and redirections.
            "printf %s %FILENAME% | sh",
            "printf %s %FILENAME% | sh 2>/dev/null",
            "printf %s %FILENAME% | sh>/dev/null",
            "printf %s %FILENAME% | xargs touch",
            "printf %s %FILENAME% |& sh",
            "bash -s < %PATH%",
            "open %PATH% > %DIR%/log",
            // The program, a code option's value, an evaluating builtin.
            "%PATH%",
            "exec %PATH%",
            "FOO=1 %PATH%",
            "env -i %PATH%",
            "cd %DIR% && %FILENAME%",
            "sh -c %FILENAME%",
            "bash -lc %FILENAME%",
            "zsh -c %FILENAME% x",
            "osascript -e %FILENAME%",
            "python3 -c %FILENAME%",
            "ruby -E x -e %FILENAME%",
            "eval %FILENAME%",
            "\"eval\" %FILENAME%",
            "e\\val %FILENAME%",
            "nice -n 10 eval %FILENAME%",
            "command eval %FILENAME%",
            "trap %FILENAME% EXIT",
            "source %PATH%",
            ". %PATH%",
            "let x+=%FILENAME%",
            "read %FILENAME%",
            "declare %FILENAME%",
            "unset %FILENAME%",
            "export %FILENAME%",
            "[[ %FILENAME% -eq 1 ]]",
            "[ -v %FILENAME% ]",
            "printf -v %FILENAME% x",
            "ssh host open %PATH%",
            // Quoting and line continuations do not hide a word.
            "sh '-c' %FILENAME%",
            "sh \"-c\" %FILENAME%",
            "sh \\-c %FILENAME%",
            "sh -\\\nc %FILENAME%",
            "sh -c \\\n %FILENAME%",
            "\\\n eval %FILENAME%",
            "ev\\\nal %FILENAME%",
            "'eval' %FILENAME%",
            "\"/bin/\"sh -c %FILENAME%",
            // An option written against the placeholder.
            "sh -c%FILENAME%",
            "perl -e%FILENAME%",
            "perl '-e'%FILENAME%",
            "perl \"-e%FILENAME%\"",
            "perl -e\"%FILENAME%\"",
            "ruby -E%FILENAME%",
            "bash -lc%FILENAME%",
            // A redirection in front of the program.
            "2>/dev/null eval %FILENAME%",
            ">x eval %FILENAME%",
            "2>&1 eval %FILENAME%",
            "2\\\n>/dev/null eval %FILENAME%",
            "</dev/null sh -c %FILENAME%",
        ] {
            assert!(refused(Shell::Posix, template), "{template:?}");
        }
        for template in [
            "%COMSPEC% /c \"open %PATH%\"",
            "cmd /c %PATH%",
            "CMD.EXE /K %PATH%",
            "pwsh -Command \"Start-Process -f %PATH%\"",
            "powershell -c %PATH%",
            "pwsh -EncodedCommand %FILENAME%",
            "powershell -Comm %PATH%",
            "call open %PATH%",
            "start \"Open!\" %PATH%",
            "open %PATH% | more",
            "x ^%PATH%",
            "open \"%PATH%\"x\"",
            "pwsh -Command%PATH%",
            "pwsh \"-Command\"%PATH%",
            "pwsh -e%PATH%",
            "cmd \"/c\" %PATH%",
            "cmd ^/c %PATH%",
            "c^md /c %PATH%",
        ] {
            assert!(refused(Shell::Cmd, template), "{template:?}");
        }
        // The documented templates, the templates 9.x tests, and other
        // plain file arguments.
        for template in [
            "xdg-open %PATH%",
            "xdg-open %DIR%",
            "open %PATH%",
            "open -R %PATH%",
            "viewer %PATH% ; cd %DIR% && echo %FILENAME%",
            "open %PATH% %FILENAME%",
            "run %FOO% 100%% %PATH%",
            "open %path% in %Dir%",
            "viewer %PATH% %FILENAME%",
            "filer %DIR% --select %FILENAME%",
            "no-such-viewer %PATH%",
            "test -f %PATH%",
            "test -d %DIR%",
            "cd %DIR% && touch %FILENAME%.seen",
            "FOO=1 true %PATH%",
            "LANG=C open %unknown% %PATH%",
            "open \"%DIR%/thumbs\"",
            "open %DIR%/x",
            "open '%DIR%/x'",
            "open -- %FILENAME%",
            "bash ~/bin/view.sh %PATH%",
            "sh -c 'open \"$1\"' sh %PATH%",
            "sh -c true %FILENAME%",
            "[ -f %PATH% ] && open %PATH%",
            "open %PATH% 2>/dev/null",
            "open %PATH% >/dev/null 2>&1",
            "( cd %DIR% && open %FILENAME% )",
            "nice -n 10 open %PATH%",
            "env DISPLAY=:0 xdg-open %PATH%",
            "open x\"%DIR%\"/'%FILENAME%'",
            "open \\\n%PATH%",
            "open \"%DIR%\"/'%FILENAME%'",
        ] {
            assert_eq!(shape::refusal(Shell::Posix, template), None, "{template:?}");
        }
        for template in [
            r#""C:\Program Files\IrfanView\i_view64.exe" %PATH%"#,
            "explorer.exe /select,%PATH%",
            "start \"\" %PATH%",
            "start \"\" \"%PATH%\"",
            "x ^^ %FILENAME%",
            r"pwsh -File C:\tools\view.ps1 %PATH%",
            "viewer %PATH% && filer %DIR%",
        ] {
            assert_eq!(shape::refusal(Shell::Cmd, template), None, "{template:?}");
        }
    }

    // Templates people use, and every template the 9.x docs and tests show.
    // The lint must accept each one.
    const MUST_PASS: &[&str] = &[
        "code -r %PATH%",
        "open -a App %PATH%",
        "open -a \"Some App\" %PATH%",
        "qlmanage -p %PATH%",
        "mpv %PATH%",
        "vlc %PATH%",
        "feh %PATH%",
        "gio open %PATH%",
        "xdg-open %PATH%",
        "xdg-open %DIR%",
        "cd %DIR% && open -- %FILENAME%",
        "open %PATH%",
        "open -R %PATH%",
        "viewer %PATH% ; cd %DIR% && echo %FILENAME%",
        "open %PATH% %FILENAME%",
        "run %FOO% 100%% %PATH%",
        "viewer %PATH% %FILENAME%",
        "viewer %PATH%",
        "filer %DIR% --select %FILENAME%",
        "filer %DIR%",
        "no-such-viewer %PATH%",
        "true %PATH%",
        "sh -c true %FILENAME%",
        "sh -c 'open \"$1\"' sh %PATH%",
    ];
    const MUST_PASS_CMD: &[&str] = &[
        "explorer.exe /select,\"%PATH%\"",
        "explorer.exe /select,%PATH%",
        "start \"\" \"%PATH%\"",
        "start \"\" %PATH%",
        r#"rundll32 "%ProgramFiles%\Windows Photo Viewer\PhotoViewer.dll", ImageView_Fullscreen %PATH%"#,
        r#""C:\Program Files\IrfanView\i_view64.exe" %PATH%"#,
        "code -r %PATH%",
        "mpv %PATH%",
        "vlc %PATH%",
        "open %PATH%",
    ];

    #[test]
    fn common_templates_are_accepted_and_use_the_variables() {
        for (shell, templates, reference) in [
            (Shell::Posix, MUST_PASS, "${TA_OPEN_"),
            (Shell::Cmd, MUST_PASS_CMD, "!TA_OPEN_"),
        ] {
            for template in templates {
                let rendered = render_for(shell, template)
                    .unwrap_or_else(|refused| panic!("{template:?}: {refused:?}"));
                assert_eq!(
                    rendered.matches(reference).count(),
                    shape::placeholders(template).len(),
                    "{template:?} became {rendered:?}"
                );
                assert!(
                    shape::placeholders(&rendered).is_empty(),
                    "{template:?} became {rendered:?}"
                );
            }
        }
    }

    // Each common template, run with stand-ins for its programs: a program
    // gets the exact path, folder or name of a hostile file as one argument,
    // and nothing runs the name.
    #[cfg(unix)]
    #[test]
    fn common_templates_get_the_file_through_the_environment() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = dir.path().join("args");
        for program in [
            "code", "open", "qlmanage", "mpv", "vlc", "feh", "gio", "xdg-open", "viewer", "filer",
            "run",
        ] {
            let stub = bin.join(program);
            std::fs::write(
                &stub,
                format!(
                    "#!/bin/sh\nprintf '%s\\0' {program} \"$@\" >> '{}'\n",
                    log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let parent = dir.path().join("d $(touch MARK)");
        std::fs::create_dir(&parent).unwrap();
        let name = "a b;$(touch MARK)'\"`touch MARK`.jpg";
        let path = parent.join(name);
        // What each program receives, one argument per \0.
        let expected = [
            ("code -r %PATH%", "code\0-r\0%PATH%\0"),
            ("open -a App %PATH%", "open\0-a\0App\0%PATH%\0"),
            (
                "open -a \"Some App\" %PATH%",
                "open\0-a\0Some App\0%PATH%\0",
            ),
            ("qlmanage -p %PATH%", "qlmanage\0-p\0%PATH%\0"),
            ("mpv %PATH%", "mpv\0%PATH%\0"),
            ("vlc %PATH%", "vlc\0%PATH%\0"),
            ("feh %PATH%", "feh\0%PATH%\0"),
            ("gio open %PATH%", "gio\0open\0%PATH%\0"),
            ("xdg-open %PATH%", "xdg-open\0%PATH%\0"),
            ("xdg-open %DIR%", "xdg-open\0%DIR%\0"),
            ("cd %DIR% && open -- %FILENAME%", "open\0--\0%FILENAME%\0"),
            ("open %PATH%", "open\0%PATH%\0"),
            ("open -R %PATH%", "open\0-R\0%PATH%\0"),
            (
                "viewer %PATH% ; cd %DIR% && echo %FILENAME%",
                "viewer\0%PATH%\0",
            ),
            ("open %PATH% %FILENAME%", "open\0%PATH%\0%FILENAME%\0"),
            ("run %FOO% 100%% %PATH%", "run\0%FOO%\x00100%%\0%PATH%\0"),
            ("viewer %PATH% %FILENAME%", "viewer\0%PATH%\0%FILENAME%\0"),
            ("viewer %PATH%", "viewer\0%PATH%\0"),
            (
                "filer %DIR% --select %FILENAME%",
                "filer\0%DIR%\0--select\0%FILENAME%\0",
            ),
            ("filer %DIR%", "filer\0%DIR%\0"),
            ("no-such-viewer %PATH%", ""),
            ("true %PATH%", ""),
            ("sh -c true %FILENAME%", ""),
            ("sh -c 'open \"$1\"' sh %PATH%", "open\0%PATH%\0"),
        ];
        assert_eq!(expected.len(), MUST_PASS.len());
        let search_path = format!("{}:/bin:/usr/bin", bin.display());
        for (template, args) in expected {
            assert!(MUST_PASS.contains(&template), "{template:?}");
            let _ = std::fs::remove_file(&log);
            let mut command = prepare(Shell::Posix, template, &path).unwrap();
            command.env("PATH", &search_path);
            wait(command, dir.path(), template);
            let args = args
                .replace("%PATH%", path.to_str().unwrap())
                .replace("%DIR%", parent.to_str().unwrap())
                .replace("%FILENAME%", name);
            assert_eq!(
                std::fs::read_to_string(&log).unwrap_or_default(),
                args,
                "{template:?}"
            );
            for place in [dir.path(), parent.as_path()] {
                assert!(!place.join("MARK").exists(), "{template:?}");
            }
        }
    }

    // The guarantee at the process boundary: no argument of the process the
    // viewer starts carries the file's path, folder or name. They travel only
    // in the TA_OPEN_* variables.
    #[cfg(not(windows))]
    #[test]
    fn the_started_process_gets_the_file_only_from_its_environment() {
        let path = Path::new("/srv/ta-open-folder-7f3a/ta-open-file-9c2e.jpg");
        let expected = [
            ("TA_OPEN_PATH", path.as_os_str()),
            ("TA_OPEN_DIR", path.parent().unwrap().as_os_str()),
            ("TA_OPEN_FILENAME", path.file_name().unwrap()),
        ];
        for (shell, templates) in [(Shell::Posix, MUST_PASS), (Shell::Cmd, MUST_PASS_CMD)] {
            for template in templates {
                let command = prepare(shell, template, path)
                    .unwrap_or_else(|refused| panic!("{template:?}: {refused:?}"));
                for arg in command.get_args() {
                    let arg = arg.to_string_lossy();
                    assert!(
                        !arg.contains("ta-open-folder-7f3a") && !arg.contains("ta-open-file-9c2e"),
                        "{template:?} put the file in the argument {arg:?}"
                    );
                }
                for (name, value) in expected {
                    assert!(
                        command
                            .get_envs()
                            .any(|(key, set)| key == name && set == Some(value)),
                        "{template:?} does not set {name}"
                    );
                }
            }
        }
    }

    // The shape rule and the substitution find the same placeholders.
    #[test]
    fn both_layers_see_the_same_placeholders() {
        for template in [
            "run %FOO% 100%% %PATH%",
            "%PATH%%DIR%%%FILENAME%",
            "a %% %filename% %x%PATH%%",
            "%%PATH%%",
        ] {
            let rendered = substitute(Shell::Posix, template).unwrap();
            assert_eq!(
                rendered.matches("${TA_OPEN_").count(),
                shape::placeholders(template).len(),
                "{template:?}"
            );
        }
    }

    #[test]
    fn cmd_expands_values_after_parsing_and_refuses_what_it_cannot_carry() {
        for (template, rendered) in [
            (
                r#""C:\Program Files\IrfanView\i_view64.exe" %PATH%"#,
                r#""C:\Program Files\IrfanView\i_view64.exe" "!TA_OPEN_PATH!""#,
            ),
            (
                "explorer.exe /select,%PATH%",
                r#"explorer.exe /select,"!TA_OPEN_PATH!""#,
            ),
            // Already inside quotes: the reference goes in as is.
            ("start \"\" \"%PATH%\"", r#"start "" "!TA_OPEN_PATH!""#),
            ("start \"\" %DIR%", r#"start "" "!TA_OPEN_DIR!""#),
            ("x ^^ %FILENAME%", r#"x ^^ "!TA_OPEN_FILENAME!""#),
        ] {
            assert_eq!(
                render_for(Shell::Cmd, template).as_deref(),
                Ok(rendered),
                "{template}"
            );
        }
        assert_eq!(substitute(Shell::Cmd, "x ^%PATH%"), Err(Refused::Template));
        // % & ^ ! are plain characters of a value expanded after parsing.
        let path = Path::new(r"C:\m\100% & b^c!x!.jpg");
        assert!(values(Shell::Cmd, path).is_ok());
        for name in ["C:\\m\\a\"b.jpg", "C:\\m\\a\nb.jpg", "C:\\m\\a\rb.jpg"] {
            assert_eq!(
                values(Shell::Cmd, Path::new(name)).err(),
                Some(Refused::Name),
                "{name:?}"
            );
        }
        // On Unix the same names pass: nothing parses the environment.
        assert!(values(Shell::Posix, Path::new("/m/a\"b\nc.jpg")).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_root_never_ends_in_a_backslash() {
        let values = values(Shell::Cmd, Path::new(r"C:\a.jpg")).unwrap();
        assert_eq!(values[1].1, r"C:\.");
    }

    #[test]
    fn a_trailing_backslash_gets_a_dot() {
        // A Unix path is the only kind this test can build on every system;
        // the rule looks at the text.
        let values = values(Shell::Cmd, Path::new("C:\\")).unwrap();
        assert!(values[0].1.to_string_lossy().ends_with("\\."));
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
        for name in ["PATH", "HOME", "DISPLAY", "LANG", "TA_OPEN_PATH"] {
            assert!(!secret(name.as_ref()), "{name}");
        }
    }

    #[test]
    fn code_option_refuses_every_later_placeholder() {
        for (shell, template) in [
            (Shell::Posix, "pwsh -Command true %FILENAME%"),
            (Shell::Posix, "pwsh -c true %FILENAME%"),
            (Shell::Posix, "pwsh -EncodedCommand %FILENAME%"),
            (Shell::Posix, "pwsh -File %PATH%"),
            (Shell::Posix, "pwsh -f %PATH%"),
            (Shell::Posix, "powershell -Command true %PATH%"),
            (Shell::Posix, "cmd /c echo x %PATH%"),
            (Shell::Cmd, "pwsh -Command true %FILENAME%"),
            (Shell::Cmd, "pwsh -c true %FILENAME%"),
            (Shell::Cmd, "pwsh -EncodedCommand %FILENAME%"),
            (Shell::Cmd, "pwsh -File %PATH%"),
            (Shell::Cmd, "powershell -Command true %PATH%"),
            (Shell::Cmd, "cmd /c echo x %PATH%"),
            (Shell::Cmd, "%COMSPEC% /c echo x %PATH%"),
        ] {
            assert!(
                matches!(render_for(shell, template), Err(Refused::Shape(_))),
                "{shell:?} {template:?} should be refused"
            );
        }
        // POSIX shells pass words after `-c CODE` as positional parameters, not code.
        // PowerShell `-EncodedCommand` takes one argument, and `-File <script>` stops option scanning.
        for (shell, template) in [
            (Shell::Posix, "sh -c true %FILENAME%"),
            (Shell::Posix, "sh -c 'open \"$1\"' sh %PATH%"),
            (Shell::Posix, "bash -c 'open \"$1\"' bash %PATH%"),
            (
                Shell::Posix,
                "pwsh -EncodedCommand aGVsbG8= -WorkingDirectory %DIR%",
            ),
            (
                Shell::Cmd,
                "pwsh -EncodedCommand aGVsbG8= -WorkingDirectory %DIR%",
            ),
            (
                Shell::Posix,
                "pwsh -File /tools/view.ps1 -Command open %PATH%",
            ),
            (
                Shell::Cmd,
                "pwsh -File /tools/view.ps1 -Command open %PATH%",
            ),
        ] {
            assert!(
                render_for(shell, template).is_ok(),
                "{shell:?} {template:?} should be accepted"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let stub = bin.join("open");
            std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            let search_path = format!("{}:/bin:/usr/bin", bin.display());
            let parent = dir.path().join("p;$(touch MARK)`touch MARK`'\"");
            std::fs::create_dir_all(&parent).unwrap();
            for name in HOSTILE {
                let path = parent.join(name);
                for template in ["sh -c true %FILENAME%", "sh -c 'open \"$1\"' sh %PATH%"] {
                    let mut cmd = prepare(Shell::Posix, template, &path).unwrap();
                    cmd.env("PATH", &search_path);
                    let status = wait(cmd, dir.path(), template);
                    assert!(status.success(), "{template:?} {name:?}");
                    for place in [dir.path(), parent.as_path()] {
                        assert!(!place.join("MARK").exists(), "{template:?} {name:?}");
                    }
                }
            }
        }
    }
}
