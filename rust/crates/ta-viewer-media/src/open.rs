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

// Substitution is single-pass, after splitting the operator's template.
// An archive filename is always data in one argument, never shell syntax.
fn render(word: &str, path: &Path) -> Option<String> {
    let mut rest = word;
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
                result.push_str(value);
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
    let words = shell_words::split(template).map_err(|_| failed())?;
    let (binary, words) = words.split_first().ok_or_else(failed)?;
    if binary.contains('%') {
        return Err(failed());
    }
    let args = words
        .iter()
        .map(|w| render(w, &path))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            Error(
                StatusCode::BAD_REQUEST,
                json!("File name cannot be passed to the command"),
            )
        })?;
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear();
    for name in [
        "PATH",
        "HOME",
        "LANG",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "SystemRoot",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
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
    #[test]
    fn placeholder_values_are_never_expanded_recursively() {
        let path = Path::new("/dir/a %DIR% %PATH%.jpg");
        assert_eq!(
            render("arg=%filename%", path).as_deref(),
            Some("arg=a %DIR% %PATH%.jpg")
        );
    }
}
