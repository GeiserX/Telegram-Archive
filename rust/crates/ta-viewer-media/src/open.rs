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
// as one shell word and substitution is single-pass, so an archive filename is
// always data, never shell syntax, and a name that spells a placeholder is not
// expanded again.
fn quote(value: &str) -> Option<String> {
    if cfg!(windows) {
        // cmd.exe expands %NAME% even inside quotes and has no escape for it,
        // and a quote or a line break would end the word or the command.
        if value.contains(['%', '"', '\r', '\n']) {
            return None;
        }
        return Some(format!("\"{value}\""));
    }
    // Python's shlex.quote.
    if value.is_empty() {
        return Some("''".into());
    }
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./_-".contains(&b))
    {
        return Some(value.into());
    }
    Some(format!("'{}'", value.replace('\'', r#"'"'"'"#)))
}

fn render(template: &str, path: &Path) -> Option<String> {
    let mut rest = template;
    let mut result = String::new();
    while let Some((prefix, suffix)) = rest.split_once('%') {
        result.push_str(prefix);
        if let Some((name, tail)) = suffix.split_once('%') {
            let value = match name.to_ascii_uppercase().as_str() {
                "PATH" => Some(path.to_str()?),
                "DIR" => Some(path.parent()?.to_str()?),
                "FILENAME" => Some(path.file_name()?.to_str()?),
                _ => None,
            };
            if let Some(value) = value {
                result.push_str(&quote(value)?);
                rest = tail;
                continue;
            }
        }
        result.push('%');
        rest = suffix;
    }
    result.push_str(rest);
    Some(result)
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
    let path = files::resolve(root, row.path.as_deref(), chat.id)
        .await
        .ok_or_else(no_file)?;
    if !folder && matches!(files::inline(&path), None | Some("application/x-tgsticker")) {
        return Err(Error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!("File type cannot be opened"),
        ));
    }
    let rendered = render(template, &path).ok_or_else(|| {
        Error(
            StatusCode::BAD_REQUEST,
            json!("File name cannot be passed to the command"),
        )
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
            Some("open 'a %DIR% %PATH%.jpg'")
        );
    }
    #[cfg(unix)]
    #[test]
    fn values_are_one_shell_word() {
        let path = Path::new("/media/7/it's $(x).jpg");
        assert_eq!(
            render("LANG=C open %Path% %unknown% %DIR%", path).as_deref(),
            Some(r#"LANG=C open '/media/7/it'"'"'s $(x).jpg' %unknown% /media/7"#)
        );
        assert_eq!(quote("").as_deref(), Some("''"));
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
