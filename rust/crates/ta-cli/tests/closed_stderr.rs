// SPDX-License-Identifier: GPL-3.0-or-later
//! A closed stderr loses diagnostics and nothing else: every command of the
//! shipped binary prints the same result and exits with the same code. Only a
//! closed stdout, where the result goes, is an error.
#![cfg(unix)]

use clap::CommandFactory;
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_telegram-archive");

type Settings = &'static [(&'static str, &'static str)];
const NONE: Settings = &[];
/// Without a session file, a command that needs Telegram stops offline, after
/// it has printed its settings and entered its handler.
const LOGIN: Settings = &[
    ("TELEGRAM_API_ID", "123456789"),
    ("TELEGRAM_API_HASH", "fixture"),
    ("TELEGRAM_PHONE", "+10000000000"),
];
const CONTAINER: Settings = &[("TA_CONTAINER_MIGRATE", "1")];
const FRESH: Settings = &[("BACKUP_PATH", "fresh")];

/// Command, options, settings, exit code and a part of its stdout.
/// Every command of the binary needs a row.
const COMMANDS: &[(&str, &str, Settings, i32, &str)] = &[
    ("auth", "", NONE, 1, ""),
    (
        "auth import-telethon",
        "--from absent.session",
        LOGIN,
        1,
        "",
    ),
    ("backup", "", LOGIN, 1, ""),
    ("schedule", "", LOGIN, 1, ""),
    ("fill-gaps", "", LOGIN, 1, ""),
    ("backfill-topics", "--chat-id 5", LOGIN, 1, ""),
    ("reclassify-round-videos", "", LOGIN, 1, ""),
    ("backfill-details", "", LOGIN, 1, ""),
    ("export", "-o out.json", NONE, 0, ""),
    ("export-chat", "--chat 5 -o -", NONE, 0, "\"chat\""),
    ("stats", "", NONE, 0, "===="),
    ("stats", "", CONTAINER, 0, "===="),
    ("status", "", NONE, 1, "Archive status"),
    ("status", "--json", NONE, 1, "\"backup\""),
    ("check-media", "", NONE, 1, "Media check"),
    ("list-chats", "", NONE, 0, "Test"),
    ("import", "-p export --merge", NONE, 0, "Import complete"),
    ("merge", "--source source.db", NONE, 0, "Merge complete"),
    ("migrate", "", NONE, 0, "up to date"),
    ("migrate", "", FRESH, 0, "up to date"),
    ("migrate", "--status", NONE, 0, "(head)"),
    ("check-health", "", NONE, 1, ""),
    ("config check", "", LOGIN, 0, "config check (backup): valid"),
    ("config show", "", LOGIN, 0, "SETTING"),
    ("config show", "--json", LOGIN, 0, "\"role\""),
    ("config migrate", "", LOGIN, 0, "# Printed by"),
    ("config docs", "", NONE, 0, "# Environment variables"),
    ("viewer", "", NONE, 0, ""),
    (
        "viewer config check",
        "",
        NONE,
        0,
        "config check (viewer): valid",
    ),
    ("viewer config show", "", NONE, 0, "SETTING"),
    ("viewer config show", "--json", NONE, 0, "\"role\""),
    ("viewer config migrate", "", NONE, 0, "# Printed by"),
    ("viewer config docs", "", NONE, 0, "# Environment variables"),
];

#[derive(Clone, Copy, Debug)]
enum Stderr {
    Open,
    /// A pipe whose reader is gone, as after `2>&1 | head`.
    BrokenPipe,
    /// No descriptor 2 at all, as after `2>&-`.
    NoDescriptor,
}

fn command(dir: &Path, words: &str, settings: Settings, stderr: Stderr) -> Command {
    let mut cmd = match stderr {
        Stderr::NoDescriptor => {
            let mut shell = Command::new("/bin/sh");
            shell.args(["-c", "exec \"$0\" \"$@\" 2>&-", BIN]);
            shell
        }
        _ => Command::new(BIN),
    };
    cmd.args(words.split_whitespace())
        .env_clear()
        .current_dir(dir)
        .env("TZ", "UTC")
        .env("BACKUP_PATH", dir.join("backups"))
        .env("SESSION_DIR", dir.join("session"))
        .env("HEARTBEAT_FILE", dir.join("beat"))
        // Two warnings for every command that loads its settings.
        .env("EVENT_WEBHOOK_ENABLED", "true")
        .env("EVENT_WEBHOOK_URL", "notaurl")
        .env("TRANSCRIPTION_ENABLED", "true")
        .env("TRANSCRIPTION_URL", "notaurl")
        .envs(settings.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(match stderr {
            Stderr::BrokenPipe => broken_pipe(),
            _ => Stdio::piped(),
        });
    cmd
}

fn broken_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

/// The exit code and stdout, in a private copy of the archive.
fn result(
    template: &Path,
    words: &str,
    settings: Settings,
    stderr: Stderr,
) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().unwrap();
    // The path the program prints: macOS links its temporary folder.
    let path = dir.path().canonicalize().unwrap();
    for file in [
        "backups/telegram_backup.db",
        "source.db",
        "export/result.json",
    ] {
        fs::create_dir_all(path.join(file).parent().unwrap()).unwrap();
        fs::copy(template.join(file), path.join(file)).unwrap();
    }
    let mut cmd = command(&path, words, settings, stderr);
    let (code, stdout) = if words.trim() == "viewer" {
        let port = TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();
        cmd.env("VIEWER_PORT", port.to_string())
            .env("ALLOW_ANONYMOUS_VIEWER", "true");
        serve(cmd, port)
    } else {
        let output = cmd.output().unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    (code, stdout.replace(path.to_str().unwrap(), "<dir>"))
}

/// Stops and reaps the viewer, however its row ends.
struct Viewer(Child);

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The viewer's exit code and stdout after a stop signal. There is no exit
/// code when it never answered.
fn serve(mut cmd: Command, port: u16) -> (Option<i32>, String) {
    let mut viewer = Viewer(cmd.spawn().unwrap());
    if !becomes_healthy(&mut viewer.0, port) {
        return (None, "the viewer never answered".into());
    }
    let stop = format!("kill -TERM {}", viewer.0.id());
    let stopped = Command::new("sh").args(["-c", &stop]).status().unwrap();
    assert!(stopped.success());
    let code = viewer.0.wait().unwrap().code();
    let mut stdout = String::new();
    let mut pipe = viewer.0.stdout.take().unwrap();
    pipe.read_to_string(&mut stdout).unwrap();
    (code, stdout)
}

/// An exit code of 0 is no result when the viewer never answered.
#[test]
fn a_viewer_that_exits_before_it_answers_has_no_exit_code() {
    let mut cmd = Command::new("true");
    cmd.stdout(Stdio::piped());
    assert_eq!(serve(cmd, 9).0, None);
}

/// Whether the viewer answers a health request before it exits or a minute
/// passes.
fn becomes_healthy(viewer: &mut Child, port: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline && viewer.try_wait().unwrap().is_none() {
        let mut answer = String::new();
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let patience = Some(Duration::from_secs(5));
            stream.set_read_timeout(patience).unwrap();
            stream.set_write_timeout(patience).unwrap();
            let _ = stream.write_all(
                b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.read_to_string(&mut answer);
        }
        if answer.starts_with("HTTP/1.1 200") {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

/// A migrated archive with one chat, signed in as `user`.
async fn archive(path: &Path, user: i64) {
    fs::create_dir_all(path.join("export")).unwrap();
    fs::write(
        path.join("export/result.json"),
        r#"{"chats":{"list":[{"id":5,"name":"Test","type":"personal_chat","messages":[{"id":1,"type":"message","date":"2024-01-01T00:00:00","date_unixtime":"1704067200","from":"Test User","from_id":"user5","text":"hi","text_entities":[]}]}]}}"#,
    )
    .unwrap();
    for words in ["migrate", "import -p export"] {
        let output = command(path, words, NONE, Stderr::Open).output().unwrap();
        assert!(output.status.success(), "{words}: {output:?}");
    }
    let url = format!("sqlite://{}/backups/telegram_backup.db", path.display());
    let db = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query("UPDATE accounts SET telegram_user_id=?")
        .bind(user)
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
}

/// An archive, and another account's archive to merge into it.
async fn template() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other");
    archive(dir.path(), 123456789).await;
    archive(&other, 987654321).await;
    fs::copy(
        other.join("backups/telegram_backup.db"),
        dir.path().join("source.db"),
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn a_closed_stderr_changes_no_result() {
    let template = template().await;
    let mut changed = vec![];
    // A few at a time: each row runs the binary three times.
    for rows in COMMANDS.chunks(6) {
        thread::scope(|scope| {
            let running: Vec<_> = rows
                .iter()
                .map(|&(name, options, settings, code, part)| {
                    let template = template.path();
                    scope.spawn(move || {
                        let words = format!("{name} {options}");
                        let open = result(template, &words, settings, Stderr::Open);
                        assert_eq!(open.0, Some(code), "{words}: {}", open.1);
                        assert!(open.1.contains(part), "{words}: {}", open.1);
                        assert_eq!(open.1.is_empty(), part.is_empty(), "{words}: {}", open.1);
                        [Stderr::BrokenPipe, Stderr::NoDescriptor]
                            .into_iter()
                            .filter_map(|stderr| {
                                let closed = result(template, &words, settings, stderr);
                                (closed != open).then(|| {
                                    format!(
                                        "{words} {settings:?} {stderr:?}: exit {:?}, {} of {} bytes",
                                        closed.0,
                                        closed.1.len(),
                                        open.1.len()
                                    )
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            for row in running {
                changed.extend(row.join().unwrap());
            }
        });
    }
    assert!(changed.is_empty(), "{changed:#?}");
}

/// The parser names the commands, nested ones too, so a new one without a row
/// fails here.
#[test]
fn every_command_has_a_row() {
    fn walk(prefix: &str, parent: &clap::Command, names: &mut BTreeSet<String>) {
        for command in parent.get_subcommands() {
            let name = format!("{prefix}{}", command.get_name());
            walk(&format!("{name} "), command, names);
            names.insert(name);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let run = |words: &str| {
        let output = command(dir.path(), words, NONE, Stderr::Open)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let mut names = BTreeSet::new();
    walk("", &ta_command::Cli::command(), &mut names);
    assert!(names.contains("backup"), "{names:?}");
    // The binary handles these before the parser that names the others.
    names.extend(["check-health", "viewer"].map(str::to_owned));
    let help = run("config --help");
    let (_, listed) = help.split_once("commands:\n").expect(&help);
    for line in listed.lines().take_while(|line| line.starts_with("  ")) {
        let name = line.split_whitespace().next().unwrap();
        names.insert(format!("config {name}"));
        names.insert(format!("viewer config {name}"));
    }
    assert!(names.contains("config check"), "{help}");
    let rows: BTreeSet<String> = COMMANDS.iter().map(|row| row.0.to_owned()).collect();
    assert_eq!(rows, names);
}

/// The result itself is lost, so this stays an error.
#[test]
fn a_closed_stdout_still_fails_a_config_command() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("backups")).unwrap();
    for words in ["check", "show", "show --json", "migrate"] {
        let words = format!("config {words}");
        let output = command(dir.path(), &words, LOGIN, Stderr::Open)
            .stdout(broken_pipe())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(74), "{words}: {stderr}");
        assert!(stderr.contains("cannot write standard output"), "{stderr}");
    }
}
