use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
};
use ta_export::{backup::*, cli::*, media::LocalMedia, *};

const GOLDEN: &str = include_str!("../../../../tests/fixtures/export_json_golden.json");

#[derive(Default)]
struct Fixture {
    messages: Vec<Value>,
    chats: Vec<Value>,
    chat_query: Option<ChatQuery>,
    backup_query: Option<BackupQuery>,
    failure: bool,
    race: Option<PathBuf>,
    error: Option<io::ErrorKind>,
    // Only the unix staging-mode test reads it.
    #[cfg_attr(not(unix), allow(dead_code))]
    staging: Option<(PathBuf, Vec<u32>)>,
}
impl Fixture {
    /// Record the mode of every staging file in the watched directory. The
    /// exporter calls this before it writes any byte to the staging file.
    fn probe(&mut self) {
        #[cfg(unix)]
        if let Some((dir, modes)) = &mut self.staging {
            use std::os::unix::fs::PermissionsExt;
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name().to_string_lossy().ends_with(".part") {
                    modes.push(entry.metadata().unwrap().permissions().mode() & 0o777);
                }
            }
        }
    }
}
impl ChatSource for Fixture {
    fn messages(&mut self, query: ChatQuery, render: bool) -> io::Result<Rows<'_>> {
        assert!(!render);
        self.chat_query = Some(query);
        self.probe();
        if let Some(kind) = self.error {
            return Err(io::Error::from(kind));
        }
        if let Some(path) = &self.race {
            fs::write(path, "different")?;
        }
        if self.failure {
            return Ok(Box::new(
                [Ok(json!({"id":1})), Err(io::Error::other("hidden"))].into_iter(),
            ));
        }
        Ok(Box::new(self.messages.iter().cloned().map(Ok)))
    }
}
impl ChatLookup for Fixture {
    fn find(&mut self, by: Lookup<'_>, account: Option<i64>) -> io::Result<Vec<Value>> {
        Ok(self
            .chats
            .iter()
            .filter(|c| {
                account.is_none_or(|n| c["account_id"] == n)
                    && match by {
                        Lookup::Username(name) => c["username"] == name,
                        Lookup::Id(id) => c["id"] == id,
                        Lookup::Ref(s) => c["ref"] == s,
                    }
            })
            .cloned()
            .collect())
    }
}
impl BackupSource for Fixture {
    fn has_chat(&mut self, id: i64) -> io::Result<bool> {
        Ok(self.chats.iter().any(|c| c["id"] == id)
            || self.messages.iter().any(|m| m["chat_id"] == id))
    }

    fn messages(&mut self, query: BackupQuery) -> io::Result<Rows<'_>> {
        self.backup_query = Some(query);
        self.probe();
        if let Some(kind) = self.error {
            return Err(kind.into());
        }
        Ok(Box::new(self.messages.iter().cloned().map(Ok)))
    }
    fn chats(&mut self) -> io::Result<Vec<Value>> {
        Ok(self.chats.clone())
    }
    fn statistics(&mut self) -> io::Result<Statistics> {
        Ok(Statistics {
            chats: 2,
            messages: 5,
            media_files: 1,
            total_size_mb: serde_json::Number::from_f64(3.25),
        })
    }
}
fn chat() -> Value {
    json!({"id":-3,"account_id":1,"username":"group","ref":"abc","type":"group","title":"A / B"})
}

#[test]
fn golden_bytes_with_render_fields_excluded() {
    let mut fixture: Value = serde_json::from_str(GOLDEN).unwrap();
    fixture["chat"]["account_id"] = json!(1);
    let mut db = Fixture {
        messages: fixture["messages"].as_array().unwrap().clone(),
        ..Fixture::default()
    };
    for row in &mut db.messages {
        row["raw"] = json!({"entities":[]});
        row["is_pinned"] = json!(false);
        for m in row["media"].as_array_mut().unwrap() {
            m["file_path"] = json!("internal");
            m["downloaded"] = json!(true);
        }
    }
    let mut out = Vec::new();
    write_chat_json(
        &mut db,
        &fixture["chat"],
        &ExportWindow::default(),
        &mut out,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        GOLDEN.trim_end_matches('\n')
    );
    assert_eq!(db.chat_query.unwrap().account_id, 1);
}

#[test]
fn json_partial_failure_and_writer_backpressure() {
    let mut db = Fixture {
        failure: true,
        ..Fixture::default()
    };
    let mut out = Vec::new();
    assert!(write_chat_json(&mut db, &chat(), &ExportWindow::default(), &mut out).is_err());
    assert!(out.ends_with(br#"    {"id": 1}"#));
    struct Reject;
    impl Write for Reject {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    db.chat_query = None;
    assert!(write_chat_json(&mut db, &chat(), &ExportWindow::default(), &mut Reject).is_err());
    assert!(db.chat_query.is_none());
}

#[test]
fn contradictory_scope_stops_json_before_the_bad_row() {
    for bad in [
        json!({"id":2,"account_id":2}),
        json!({"id":2,"chat_id":-4}),
        json!({"id":2,"transcripts":[{"message_id":1}]}),
    ] {
        let mut db = Fixture {
            messages: vec![json!({"id":1}), bad],
            ..Default::default()
        };
        let mut out = Vec::new();
        let err =
            write_chat_json(&mut db, &chat(), &ExportWindow::default(), &mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(out.ends_with(br#"    {"id": 1}"#));
    }
}

#[test]
fn windows_and_archive_changes() {
    let start = "2026-02-01";
    let end = "2026-02-02";
    let window = parse_export_window(
        Some(start),
        Some(end),
        Some(" 2026-02-01 12:00:00.25+02:00 "),
    )
    .unwrap();
    let q = window.query(&chat()).unwrap();
    assert_eq!(
        window.filters().unwrap(),
        json!({"from":start,"to":end,"changed_since":"2026-02-01T10:00:00.250000"})
    );
    let key = MessageKey {
        account_id: 1,
        chat_id: -3,
        date: parse_utc_timestamp("2026-02-02T23:59:59Z").unwrap(),
        latest_change: q.changed_since,
    };
    assert!(q.matches(key));
    assert!(!q.matches(MessageKey {
        account_id: 2,
        ..key
    }));
    assert!(!q.matches(MessageKey {
        date: q.to.unwrap(),
        ..key
    }));
    assert!(!q.matches(MessageKey {
        latest_change: q.from,
        ..key
    }));
    assert_eq!(q.to.unwrap(), parse_utc_timestamp("2026-02-03").unwrap());
    assert_eq!(
        parse_export_bound("9999-12-31", "to", true)
            .unwrap()
            .to_string(),
        "9999-12-31T23:59:59.999999"
    );
    assert_eq!(
        parse_export_bound("2026-02-02T01:00+01:00", "to", true).unwrap(),
        parse_utc_timestamp(end).unwrap()
    );
    assert!(parse_export_window(Some("2026-02-03"), Some(end), None).is_err());
    for bad in [
        "",
        " ",
        "0001-01-01T00:00:00+01:00",
        "bad",
        "2026-13-01",
        "2026-02-30",
    ] {
        assert!(parse_utc_timestamp(bad).is_err());
    }
    let mut out = Vec::new();
    write_chat_json(&mut Fixture::default(), &chat(), &window, &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().ends_with(
        "\"changed_since\": \"2026-02-01T10:00:00.250000\"},\n  \"messages\": [\n\n  ]\n}"
    ));
}

#[test]
fn options_and_names() {
    assert!(
        parse_export_options("json", None, None, None)
            .unwrap()
            .is_none()
    );
    for s in ["", "0", "-1", "3901", "00001", "1.5", "+1"] {
        assert!(parse_export_options("html", None, Some(s), None).is_err());
    }
    assert_eq!(
        parse_export_options("html", None, None, None).unwrap(),
        Some(HtmlExportOptions::default())
    );
    assert!(
        !parse_export_options("html", Some("photo, gif, "), Some("3900"), Some("FALSE"))
            .unwrap()
            .unwrap()
            .players
    );
    assert!(
        parse_media_kinds(Some("gif,other"))
            .unwrap_err()
            .to_string()
            .contains("'other'")
    );
    assert!(parse_export_options("html", None, None, Some("no")).is_err());
    assert_eq!(export_names(&json!({"id":4,"ref":"ref"})).1, "ref");
    assert_eq!(
        export_filename(&export_names(&chat()).1, "html"),
        "A  B_export.zip"
    );
}

#[test]
fn recovery_snapshot_counts_and_dates() {
    let mut db = Fixture {
        chats: vec![chat(), chat()],
        messages: vec![
            json!({"id":1,"account_id":1,"date":"2026-02-02 00:00:00","media":[],"versions":[{"date":"2025-01-01 00:00:00","media":[{"media_id":"older","file_path":"internal"}]}],"transcripts":[{"media_id":"older","text":"words","copied_from_id":2}],"snapshots":[{},{}]}),
            json!({"id":1,"account_id":2,"versions":[],"media":[],"raw_data":{"geo":{}}}),
        ],
        ..Default::default()
    };
    let filters = BackupFilters {
        chat_id: Some(-3),
        start_date: Some("2026-02-01".into()),
        end_date: Some("2026-02-02".into()),
        changed_since: Some("2026-03-01T01:00+01:00".into()),
    };
    let mut out = Vec::new();
    assert_eq!(write_backup(&mut db, &filters, &mut out).unwrap(), 2);
    let q = db.backup_query.unwrap();
    let key = MessageKey {
        account_id: 1,
        chat_id: -3,
        date: q.end.unwrap(),
        latest_change: q.changed_since,
    };
    assert!(q.matches(key));
    assert!(!q.matches(MessageKey {
        date: parse_utc_timestamp("2026-02-02T00:00:01").unwrap(),
        ..key
    }));
    let data: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(out, serde_json::to_vec_pretty(&data).unwrap());
    assert_eq!(
        data["statistics"],
        json!({"total_messages":2,"total_chats":2,"total_message_versions":1,"total_transcripts":1,"total_message_snapshots":2})
    );
    assert_eq!(data["filters"]["changed_since"], "2026-03-01T00:00:00");
    assert_eq!(
        data["messages"][0]["versions"][0]["media"][0],
        json!({"media_id":"older"})
    );
    assert_eq!(
        data["messages"][0]["transcripts"],
        json!([{"media_id":"older","text":"words"}])
    );
    assert!(data["messages"][1].get("transcripts").is_none());
    assert_eq!(data["messages"][1]["raw_data"], json!({"geo":{}}));
    assert_eq!(data["chats"].as_array().unwrap().len(), 2);
}

fn run(db: &mut Fixture, argv: &[&str]) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let args = ChatArgs::try_parse_from(std::iter::once("export-chat").chain(argv.iter().copied()))
        .unwrap();
    let code = args.run(
        db,
        &mut LocalMedia(None),
        export_timezone(None),
        "",
        &mut out,
        &mut err,
    );
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}
#[test]
fn chat_lookup_and_stdout() {
    let mut db = Fixture {
        chats: vec![chat()],
        ..Default::default()
    };
    for id in ["-3", "@group", "abc"] {
        let (code, out, err) = run(&mut db, &["--chat", id, "-o", "-"]);
        assert_eq!((code, err), (0, String::new()));
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["chat"]["id"],
            -3
        );
    }
    assert_eq!(run(&mut db, &["--chat", "unknown"]).0, 1);
    assert_eq!(run(&mut db, &["--chat", "abc", "--media", "file"]).0, 2);
    assert_eq!(
        run(&mut db, &["--chat", "abc", "-o", "-", "--format", "html"]).2,
        "Export refused: --output - writes JSON only; give a file name for --format html\n"
    );
    let mut second = chat();
    second["account_id"] = json!(2);
    db.chats.push(second);
    assert_eq!(
        run(&mut db, &["--chat", "@group"]).2,
        "Export refused: accounts 1, 2 all hold that chat; pass --account.\n"
    );
    assert_eq!(
        run(&mut db, &["--chat", "@group", "--account", "2", "-o", "-"]).0,
        0
    );
    assert_eq!(db.chat_query.unwrap().account_id, 2);
    db.chats[1]["account_id"] = json!(1);
    assert!(
        run(&mut db, &["--chat", "@group"])
            .2
            .contains("pass the chat id or ref")
    );
}

#[test]
fn atomic_output_and_races() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.json");
    let mut db = Fixture {
        chats: vec![chat()],
        race: Some(path.clone()),
        ..Default::default()
    };
    let args = ["--chat", "abc", "-o", path.to_str().unwrap(), "--force"];
    assert_eq!(run(&mut db, &args[..4]).0, 2);
    db.race = None;
    assert_eq!(run(&mut db, &args[..4]).0, 2);
    db.failure = true;
    assert_eq!(run(&mut db, &args).2, "Export failed: OSError\n");
    assert_eq!(fs::read_to_string(&path).unwrap(), "different");
    db.failure = false;
    assert_eq!(run(&mut db, &args).0, 0);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(fs::read_to_string(&path).unwrap().contains("\"messages\""));
}

#[test]
fn source_error_is_not_reported_as_an_existing_destination() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.json");
    let mut db = Fixture {
        chats: vec![chat()],
        error: Some(io::ErrorKind::AlreadyExists),
        ..Default::default()
    };
    let (code, _, err) = run(&mut db, &["--chat", "abc", "-o", path.to_str().unwrap()]);
    assert_eq!((code, err.as_str()), (1, "Export failed: OSError\n"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

fn save(db: &mut Fixture, output: &std::path::Path) -> (i32, String) {
    let output = output.to_str().unwrap();
    let args = BackupArgs::try_parse_from(["backup", "export", "-o", output]).unwrap();
    let mut err = Vec::new();
    let code = args.run(db, &mut Vec::new(), &mut err);
    let err = String::from_utf8(err).unwrap();
    (
        code,
        err.strip_prefix("Starting export...\n").unwrap().to_owned(),
    )
}

/// 9.x names the path of the user, and `export-chat` the type of the error.
#[test]
fn a_refused_output_is_named_and_never_its_staging_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Fixture {
        chats: vec![chat()],
        ..Default::default()
    };
    let folder = dir.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let file = dir.path().join("file");
    fs::write(&file, "").unwrap();
    let below = file.join("out.json");
    for output in [&folder, &below] {
        let (code, err) = save(&mut db, output);
        assert_eq!(code, 1);
        assert!(err.starts_with("Export failed: "), "{err}");
        assert!(
            err.ends_with(&format!(": '{}'\n", output.display())),
            "{err}"
        );
        assert!(
            err.contains("(os error ") && !err.contains(".export-"),
            "{err}"
        );
    }
    // The folder that would hold the file does not exist.
    let absent = dir.path().join("absent").join("out.json");
    let (code, _, err) = run(&mut db, &["--chat", "abc", "-o", absent.to_str().unwrap()]);
    assert_eq!(
        (code, err.as_str()),
        (1, "Export failed: FileNotFoundError\n")
    );
    #[cfg(unix)]
    {
        let out = folder.to_str().unwrap();
        let err = run(&mut db, &["--chat", "abc", "-o", out, "--force"]).2;
        assert_eq!(err, "Export failed: IsADirectoryError\n");
        let err = run(&mut db, &["--chat", "abc", "-o", below.to_str().unwrap()]).2;
        assert_eq!(err, "Export failed: NotADirectoryError\n");
    }
    // An error of the archive is not about the output.
    db.error = Some(io::ErrorKind::PermissionDenied);
    let (_, err) = save(&mut db, &dir.path().join("out.json"));
    assert_eq!(err, "Export failed: permission denied\n");
    let mut left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["file", "folder"]);
}

/// 9.x opens the output and writes, so a pipe or a device takes the export and
/// stays what it is.
#[cfg(unix)]
#[test]
fn an_output_that_is_no_file_takes_the_export_itself() {
    use std::os::{fd::AsRawFd, unix::fs::FileTypeExt};
    let dir = tempfile::tempdir().unwrap();
    let mut db = Fixture {
        chats: vec![chat()],
        ..Default::default()
    };
    let read = |text: &str| serde_json::from_str::<Value>(text).unwrap()["chats"][0]["id"].clone();
    let pipe = dir.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    // Open at both ends, so that no side waits for the other.
    let mut open = fs::File::options();
    let mut reader = open.read(true).write(true).open(&pipe).unwrap();
    let (code, err) = save(&mut db, &pipe);
    assert_eq!(code, 0, "{err}");
    assert!(pipe.metadata().unwrap().file_type().is_fifo());
    let mut got = vec![0; 65536];
    let n = io::Read::read(&mut reader, &mut got).unwrap();
    assert_eq!(read(std::str::from_utf8(&got[..n]).unwrap()), -3);
    // What `-o /dev/stdout > file` opens.
    let file = tempfile::NamedTempFile::new().unwrap();
    let path = PathBuf::from(format!("/dev/fd/{}", file.as_file().as_raw_fd()));
    let (code, err) = save(&mut db, &path);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read(&fs::read_to_string(file.path()).unwrap()), -3);
    #[cfg(target_os = "linux")]
    {
        // Through a link, so that a fault cannot replace the device itself.
        let full = dir.path().join("full");
        std::os::unix::fs::symlink("/dev/full", &full).unwrap();
        let expected = format!(
            "Export failed: No space left on device (os error 28): '{}'\n",
            full.display()
        );
        assert_eq!(save(&mut db, &full), (1, expected));
        assert!(full.is_symlink());
    }
}

/// 9.x opens the output, so a link stays and its target gets the export.
#[cfg(unix)]
#[test]
fn an_output_that_is_a_link_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Fixture {
        chats: vec![chat()],
        ..Default::default()
    };
    fs::write(dir.path().join("old"), "x".repeat(10_000)).unwrap();
    fs::create_dir(dir.path().join("folder")).unwrap();
    let mut wrong = Vec::new();
    for target in ["old", "missing", "folder"] {
        let link = dir.path().join(format!("to-{target}"));
        std::os::unix::fs::symlink(target, &link).unwrap();
        let (code, err) = save(&mut db, &link);
        let refused = format!(
            "Export failed: Is a directory (os error 21): '{}'\n",
            link.display()
        );
        let good = if target == "folder" {
            (code, err) == (1, refused)
        } else {
            let text = fs::read_to_string(dir.path().join(target)).unwrap_or_default();
            code == 0 && serde_json::from_str::<Value>(&text).is_ok()
        };
        if !good || !link.is_symlink() {
            wrong.push((target, code, link.is_symlink()));
        }
    }
    assert_eq!(wrong, []);
    let left = fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 6);
}

/// 9.x reads the archive before it opens the output, so a failed export leaves
/// the file behind a link as it was and creates no missing one.
#[cfg(unix)]
#[test]
fn an_unreadable_archive_leaves_the_file_behind_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Fixture {
        error: Some(io::ErrorKind::PermissionDenied),
        ..Default::default()
    };
    let old = dir.path().join("old");
    fs::write(&old, "previous").unwrap();
    for target in ["old", "missing"] {
        let link = dir.path().join(format!("to-{target}"));
        std::os::unix::fs::symlink(target, &link).unwrap();
        let expected = (1, "Export failed: permission denied\n".into());
        assert_eq!(save(&mut db, &link), expected, "{target}");
    }
    assert_eq!(fs::read(&old).unwrap(), b"previous");
    assert!(!dir.path().join("missing").exists());
}

/// 9.x writes into the file, so the folder needs no write permission. Only an
/// existing file is written this way, and `export-chat` never writes so.
#[cfg(unix)]
#[test]
fn a_file_in_a_folder_that_takes_no_new_file_is_written() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let mode = |path: &std::path::Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let output = dir.path().join("out.json");
    fs::write(&output, "previous").unwrap();
    mode(&output, 0o640);
    mode(dir.path(), 0o555);
    if tempfile::tempfile_in(dir.path()).is_ok() {
        return; // The superuser may write everywhere.
    }
    let before = output.metadata().unwrap();
    let mut db = Fixture {
        chats: vec![chat()],
        error: Some(io::ErrorKind::PermissionDenied),
        ..Default::default()
    };
    let previous = || assert_eq!(fs::read(&output).unwrap(), b"previous");
    let unread = (1, "Export failed: permission denied\n".into());
    assert_eq!(save(&mut db, &output), unread);
    previous();
    db.error = None;
    let chat = ["--chat", "abc", "-o", output.to_str().unwrap(), "--force"];
    assert_eq!(run(&mut db, &chat).2, "Export failed: PermissionError\n");
    previous();
    let denied = |path: &std::path::Path| {
        let path = path.display();
        (
            1,
            format!("Export failed: Permission denied (os error 13): '{path}'\n"),
        )
    };
    mode(&output, 0o440);
    assert_eq!(save(&mut db, &output), denied(&output));
    previous();
    mode(&output, 0o640);
    let new = dir.path().join("new.json");
    assert_eq!(save(&mut db, &new), denied(&new));
    let (code, err) = save(&mut db, &output);
    assert_eq!(code, 0, "{err}");
    let text = fs::read_to_string(&output).unwrap();
    assert!(serde_json::from_str::<Value>(&text).is_ok());
    let after = output.metadata().unwrap();
    assert_eq!(
        (after.ino(), after.mode()),
        (before.ino(), before.mode()),
        "the file itself is written"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    mode(dir.path(), 0o755);
}

/// Runs `test` again with files that cannot grow past `blocks`. True in that run.
#[cfg(unix)]
fn limited(test: &str, blocks: u32, temporary: Option<&str>) -> bool {
    let limited = "TA_TEST_LIMITED_FILES";
    if std::env::var_os(limited).is_some() {
        return true;
    }
    let mut run = std::process::Command::new("sh");
    let script = format!(r#"trap "" XFSZ && ulimit -f {blocks} && exec "$0" "$@""#);
    run.args(["-c", &script])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", test])
        .env(limited, "1");
    if let Some(folder) = temporary {
        run.env("TMPDIR", folder);
    }
    let run = run.output().unwrap();
    let out = String::from_utf8_lossy(&run.stdout);
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && out.contains("1 passed"),
        "{out}{err}"
    );
    false
}

/// 9.x needs no temporary folder for this export, so one that is full or
/// missing must not fail it. The output is a pipe, which has no size limit.
#[cfg(unix)]
#[test]
fn a_full_or_missing_temporary_folder_does_not_stop_the_export() {
    let test = "a_full_or_missing_temporary_folder_does_not_stop_the_export";
    // The first takes one part of the copy at least and never all of it.
    let full = limited(test, 3000, None);
    if !full {
        limited(test, 3000, Some("/missing"));
        return;
    }
    let pipe = PathBuf::from(format!("/tmp/ta-export-{}", std::process::id()));
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let reader = std::thread::spawn({
        let pipe = pipe.clone();
        move || fs::read(pipe).unwrap()
    });
    let mut db = Fixture {
        messages: (1..=7)
            .map(|id| json!({"id":id,"account_id":1,"chat_id":-3,"text":id.to_string().repeat(700_000)}))
            .collect(),
        ..Default::default()
    };
    let (code, err) = save(&mut db, &pipe);
    fs::remove_file(&pipe).unwrap();
    assert_eq!(code, 0, "{err}");
    let got: Value = serde_json::from_slice(&reader.join().unwrap()).unwrap();
    assert_eq!(got["statistics"]["total_messages"], 7);
    assert!(got["messages"] == json!(db.messages), "rows differ");
}

/// A disk that takes no more bytes, without a full disk: the system refuses to
/// let a file of this process grow past a limit. A large export fails while it
/// is written and a small one when its buffer is flushed. The old file stays.
#[cfg(unix)]
#[test]
fn an_output_that_cannot_grow_is_named() {
    if !limited("an_output_that_cannot_grow_is_named", 1, None) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.json");
    fs::write(&output, "previous").unwrap();
    for size in [20_000, 3_000] {
        let mut db = Fixture {
            chats: vec![json!({"id":-3,"title":"x".repeat(size)})],
            ..Default::default()
        };
        assert_eq!(
            save(&mut db, &output),
            (
                1,
                format!(
                    "Export failed: File too large (os error 27): '{}'\n",
                    output.display()
                )
            ),
            "{size}"
        );
    }
    assert_eq!(fs::read(&output).unwrap(), b"previous");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn an_output_without_permission_keeps_its_type() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let output = locked.join("out.json");
    // Root writes anywhere.
    if fs::File::create(&output).is_ok() {
        return;
    }
    let mut db = Fixture {
        chats: vec![chat()],
        ..Default::default()
    };
    assert_eq!(
        save(&mut db, &output).1,
        format!(
            "Export failed: Permission denied (os error 13): '{}'\n",
            output.display()
        )
    );
    let err = run(&mut db, &["--chat", "abc", "-o", output.to_str().unwrap()]).2;
    assert_eq!(err, "Export failed: PermissionError\n");
}

#[cfg(unix)]
#[test]
fn replaced_exports_keep_their_mode_and_staging_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let dir = tempfile::tempdir().unwrap();
    // What a plain create gives under the current umask.
    let fresh = dir.path().join("fresh");
    fs::write(&fresh, "").unwrap();
    let fresh = mode(&fresh);
    let backup = dir.path().join("backup.json");
    fs::write(&backup, "previous").unwrap();
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o600)).unwrap();
    let mut db = Fixture {
        staging: Some((dir.path().to_owned(), vec![])),
        ..Default::default()
    };
    let cmd =
        BackupArgs::try_parse_from(["backup", "export", "-o", backup.to_str().unwrap()]).unwrap();
    assert_eq!(cmd.run(&mut db, &mut Vec::new(), &mut Vec::new()), 0);
    assert_ne!(fs::read(&backup).unwrap(), b"previous");
    assert_eq!(mode(&backup), 0o600);
    // A forced chat export keeps the replaced file's mode too.
    let out = dir.path().join("out.json");
    fs::write(&out, "previous").unwrap();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o640)).unwrap();
    db.chats = vec![chat()];
    let path = out.to_str().unwrap();
    assert_eq!(run(&mut db, &["--chat", "abc", "-o", path, "--force"]).0, 0);
    assert_eq!(mode(&out), 0o640);
    // A new file gets the umask's mode.
    let new = dir.path().join("new.json");
    assert_eq!(
        run(&mut db, &["--chat", "abc", "-o", new.to_str().unwrap()]).0,
        0
    );
    assert_eq!(mode(&new), fresh);
    let staged = &db.staging.unwrap().1;
    assert_eq!(staged, &[0o600; 3]);
}

/// A forced chat export and a backup export keep the replaced file's group.
/// Needs a second group of the test user; skipped when there is none.
#[cfg(unix)]
#[test]
fn replaced_exports_keep_their_group() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let fresh = dir.path().join("fresh");
    fs::write(&fresh, "").unwrap();
    let default = fs::metadata(&fresh).unwrap().gid();
    let ids = std::process::Command::new("id").arg("-G").output().unwrap();
    let Some(other) = String::from_utf8(ids.stdout)
        .unwrap()
        .split_whitespace()
        .filter_map(|g| g.parse::<u32>().ok())
        .find(|&g| g != default)
    else {
        eprintln!("skipped: the test user belongs to one group only");
        return;
    };
    let prepare = |name: &str| {
        let p = dir.path().join(name);
        fs::write(&p, "previous").unwrap();
        std::os::unix::fs::chown(&p, None, Some(other)).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
        p
    };
    let check = |p: &std::path::Path| {
        let m = fs::metadata(p).unwrap();
        assert_ne!(fs::read(p).unwrap(), b"previous");
        assert_eq!((m.gid(), m.permissions().mode() & 0o777), (other, 0o640));
    };
    let out = prepare("out.json");
    let mut db = Fixture {
        chats: vec![chat()],
        ..Default::default()
    };
    let path = out.to_str().unwrap();
    assert_eq!(run(&mut db, &["--chat", "abc", "-o", path, "--force"]).0, 0);
    check(&out);
    let backup = prepare("backup.json");
    let cmd =
        BackupArgs::try_parse_from(["backup", "export", "-o", backup.to_str().unwrap()]).unwrap();
    assert_eq!(cmd.run(&mut db, &mut Vec::new(), &mut Vec::new()), 0);
    check(&backup);
}

#[test]
fn recovery_preserves_previous_file_on_misaligned_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("backup.json");
    fs::write(&path, "previous").unwrap();
    let mut db = Fixture {
        messages: vec![
            json!({"id":1,"chat_id":-3,"account_id":1}),
            json!({"id":1,"chat_id":-3,"account_id":2,"transcripts":[{"account_id":1}]}),
        ],
        ..Default::default()
    };
    let cmd =
        BackupArgs::try_parse_from(["backup", "export", "-o", path.to_str().unwrap()]).unwrap();
    assert_eq!(cmd.run(&mut db, &mut Vec::new(), &mut Vec::new()), 1);
    assert_eq!(fs::read(&path).unwrap(), b"previous");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn backup_cli() {
    let mut db = Fixture {
        chats: vec![
            json!({"account_id":1,"id":1,"type":"private","first_name":"First","last_name":"Last","updated_at":"2026-01-02T01:02:03.456"}),
        ],
        ..Default::default()
    };
    let mut execute = |args: &[&str]| {
        let cmd = BackupArgs::try_parse_from(std::iter::once("backup").chain(args.iter().copied()))
            .unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = cmd.run(&mut db, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };
    assert!(execute(&[]).1.contains("list-chats"));
    let table = execute(&["list-chats"]).1;
    assert!(
        table.contains("First Last")
            && table.contains("2026-01-02T01:02:03 ")
            && table.ends_with("Total: 1 account-chat pair\n\n")
    );
    assert!(
        execute(&["stats"]).1.contains(
            "Total messages:      5\nDownloaded media:    1\nTotal storage:       3.25 MB"
        )
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/backup.json");
    let args = [
        "export",
        "-o",
        path.to_str().unwrap(),
        "--changed-since",
        "bad",
    ];
    assert_eq!(
        execute(&args).2,
        "Export failed: Invalid --changed-since timestamp: 'bad'. Use ISO 8601.\n"
    );
    assert!(!path.exists());
    assert!(execute(&args[..3]).2.contains("Exported 0 messages"));
    assert!(path.exists());
}

#[test]
fn export_day_bounds_cover_basic_dates_and_the_final_microsecond() {
    for date in ["99991231", "9999-12-31"] {
        let window =
            parse_export_window(Some("9999-12-31T23:59:59.999999"), Some(date), None).unwrap();
        assert_eq!(window.parsed_to, None);
        assert_eq!(window.filters().unwrap()["to"], date);
    }
    let bound = |s| {
        parse_export_window(None, Some(s), None)
            .unwrap()
            .parsed_to
            .unwrap()
    };
    assert_eq!(bound("20240105"), bound("2024-01-06T00:00:00"));
    assert_ne!(bound("20240105"), bound("20240105T00:00:00"));
    assert_eq!(
        bound("9999-12-31T23:59:59.999999").to_string(),
        "9999-12-31T23:59:59.999999"
    );
}

#[test]
fn per_account_chats_and_downloaded_media_are_labeled() {
    let mut db = Fixture {
        chats: [1, 2]
            .map(|id| json!({"id":123456789,"account_id":id,"type":"group","title":"Shared"}))
            .into(),
        ..Default::default()
    };
    let mut out = Vec::new();
    list_chats(&db.chats, &mut out).unwrap();
    let table = String::from_utf8(out).unwrap();
    assert!(table.contains("Account"));
    let rows: Vec<_> = table
        .lines()
        .filter(|line| line.contains("123456789"))
        .map(|line| line.split_whitespace().take(2).collect::<Vec<_>>())
        .collect();
    assert_eq!(rows, [["1", "123456789"], ["2", "123456789"]]);
    assert!(table.contains("2 account-chat pairs"));

    let mut out = Vec::new();
    write_backup(&mut db, &BackupFilters::default(), &mut out).unwrap();
    let data: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        data["statistics"]["total_chats"],
        data["chats"].as_array().unwrap().len()
    );

    let mut out = Vec::new();
    show_statistics(Statistics::default(), &mut out).unwrap();
    let stats = String::from_utf8(out).unwrap();
    assert!(stats.contains("Chats (per account)"));
    assert!(stats.contains("Downloaded media"));
}

/// Runs `test` again as root in its own mount namespace. True in that run.
/// Only root and the CI runner can do this; the runner may not skip it.
#[cfg(target_os = "linux")]
fn as_root(test: &str) -> bool {
    let root = "TA_TEST_AS_ROOT";
    if std::env::var_os(root).is_some() {
        return true;
    }
    let ci = std::env::var_os("GITHUB_ACTIONS").is_some();
    let command = |program: &std::path::Path| {
        let mut run = std::process::Command::new(if ci { "sudo" } else { "env" });
        run.args(if ci { &["-n", "env"][..] } else { &[] });
        run.arg(format!("{root}=1")).args(["unshare", "--mount"]);
        run.arg(program);
        run
    };
    if !ci && !command("true".as_ref()).output().unwrap().status.success() {
        eprintln!("skipped: needs root and its own mounts");
        return false;
    }
    passes(command(&std::env::current_exe().unwrap()), test);
    false
}

#[cfg(target_os = "linux")]
fn passes(mut run: std::process::Command, test: &str) {
    let run = run.args(["--exact", "--nocapture", test]).output().unwrap();
    let out = String::from_utf8_lossy(&run.stdout);
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && out.contains("1 passed"),
        "{out}{err}"
    );
}

/// 9.x writes into a mounted file, so the folder around it needs no room.
#[cfg(target_os = "linux")]
#[test]
fn a_mounted_file_is_written_even_in_a_full_folder() {
    use std::os::unix::fs::MetadataExt;
    if !as_root("a_mounted_file_is_written_even_in_a_full_folder") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sh = |script: &str| {
        let mut run = std::process::Command::new("sh");
        let run = run.args(["-ec", script]).current_dir(dir.path()).status();
        assert!(run.unwrap().success(), "{script}");
    };
    // One folder holds 16 KB in all, the other shares the disk of the file.
    sh("mkdir full same; mount -t tmpfs -o size=16k tmpfs full
        for name in full same; do
            printf previous >$name.json; : >$name/out.json
            mount --bind $name.json $name/out.json
        done");
    for name in ["full", "same"] {
        let mut db = Fixture {
            chats: vec![json!({"id":-3,"title":"x".repeat(100_000)})],
            error: Some(io::ErrorKind::PermissionDenied),
            ..Default::default()
        };
        let file = dir.path().join(format!("{name}.json"));
        let output = dir.path().join(name).join("out.json");
        let unread = (1, "Export failed: permission denied\n".into());
        assert_eq!(save(&mut db, &output), unread, "{name}");
        assert_eq!(fs::read(&file).unwrap(), b"previous", "{name}");
        db.error = None;
        let inode = file.metadata().unwrap().ino();
        let (code, err) = save(&mut db, &output);
        assert_eq!(code, 0, "{name}: {err}");
        assert_eq!(file.metadata().unwrap().ino(), inode, "{name}");
        let text = fs::read_to_string(&file).unwrap();
        assert!(serde_json::from_str::<Value>(&text).is_ok(), "{name}");
        assert_eq!(fs::read_dir(output.parent().unwrap()).unwrap().count(), 1);
    }
    sh("umount full/out.json same/out.json full");
}

/// An export by root leaves another user's file to that user. Where the system
/// refuses to give the new file away, `export` writes into the old one. If the
/// disk has no room for that copy, the new file replaces the old one.
#[cfg(target_os = "linux")]
#[test]
fn replaced_exports_keep_their_owner() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let test = "replaced_exports_keep_their_owner";
    let mut long = chat();
    long["title"] = json!("x".repeat(100_000));
    let mut db = Fixture {
        chats: vec![long],
        ..Default::default()
    };
    let refused = "TA_TEST_WITHOUT_CHOWN";
    if let Some(output) = std::env::var_os(refused) {
        assert_eq!(save(&mut db, output.as_ref()).0, 0);
        return;
    }
    if !as_root(test) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mount = |args: &[&str]| {
        let mut run = std::process::Command::new(args[0]);
        let run = run.args(&args[1..]).arg(dir.path()).status();
        assert!(run.unwrap().success(), "{args:?}");
    };
    for case in ["export", "export-chat", "refused", "full"] {
        // Room for the old file and one export, not for two.
        if case == "full" {
            mount(&["mount", "-t", "tmpfs", "-o", "size=160k", "tmpfs"]);
        }
        let output = dir.path().join(case);
        fs::write(&output, "x".repeat(10_000)).unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::chown(&output, Some(1000), Some(1000)).unwrap();
        let inode = output.metadata().unwrap().ino();
        let path = output.to_str().unwrap();
        match case {
            "export" => assert_eq!(save(&mut db, &output).0, 0),
            "export-chat" => {
                assert_eq!(run(&mut db, &["--chat", "abc", "-o", path, "--force"]).0, 0);
            }
            _ => {
                let mut run = std::process::Command::new("setpriv");
                run.arg("--bounding-set=-chown").env(refused, path);
                run.arg(std::env::current_exe().unwrap());
                passes(run, test);
            }
        }
        let after = output.metadata().unwrap();
        let owner = if case == "full" { 0 } else { 1000 };
        assert_eq!(
            (after.uid(), after.gid(), after.mode() & 0o7777),
            (owner, owner, 0o600),
            "{case}"
        );
        assert_eq!(after.ino() == inode, case == "refused", "{case}");
        let text = fs::read_to_string(&output).unwrap();
        assert!(serde_json::from_str::<Value>(&text).is_ok(), "{case}");
    }
    mount(&["umount"]);
}
