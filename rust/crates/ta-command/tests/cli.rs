use clap::CommandFactory;
use futures_executor::block_on;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use ta_command::*;
use tempfile::{TempDir, tempdir};

const BIN: &str = "archive-tg";

#[derive(Default)]
struct Recorder {
    calls: Vec<String>,
    /// The settings the last migrate, backup or status ran with.
    seen: BTreeMap<String, String>,
    unhealthy: bool,
    rows: u64,
    migrate_warnings: Vec<String>,
    migrate_fails: bool,
    flood: Option<u64>,
    merge_fails: Option<String>,
    ends: Option<&'static str>,
}

impl Recorder {
    fn record(&mut self, s: impl Into<String>) -> HandlerResult {
        self.calls.push(s.into());
        self.ends.map_or(Ok(()), |text| Err(Failure::failed(text)))
    }
}

impl Handlers for Recorder {
    async fn migration_status(&mut self, env: &Environment) -> HandlerResult<String> {
        self.record(format!(
            "migration-status {}",
            env.get("DATABASE_PATH").unwrap_or("default")
        ))?;
        Ok("Database schema revision: 001".into())
    }
    async fn migrate(&mut self, env: &Environment) -> HandlerResult<Vec<String>> {
        self.seen = env.values().clone();
        self.record(format!(
            "migrate {}",
            env.get("DATABASE_PATH").unwrap_or("default")
        ))?;
        if self.migrate_fails {
            return Err(Failure::Failed("fixture migration failed".into()));
        }
        Ok(self.migrate_warnings.clone())
    }
    async fn backfill_topics(&mut self, ctx: Context<'_>, id: i64) -> HandlerResult<bool> {
        for key in ["DOWNLOAD_MEDIA", "SYNC_DELETIONS_EDITS", "VERIFY_MEDIA"] {
            assert_eq!(ctx.env.get(key), Some("false"));
        }
        assert_eq!(ctx.env.get("CHAT_IDS").unwrap(), id.to_string());
        self.record(format!("reset {id}"))?;
        if self.rows == 0 {
            return Ok(false);
        }
        self.record("layout")?;
        self.backup(ctx).await?;
        Ok(true)
    }
    async fn migrate_shared_media(&mut self, _: Context<'_>) -> HandlerResult {
        self.record("layout")
    }
    async fn auth(&mut self, ctx: Context<'_>, qr: bool) -> HandlerResult {
        self.record(format!("auth {qr} {}", ctx.config.accounts.len()))
    }
    async fn import_telethon(
        &mut self,
        _: Context<'_>,
        from: String,
        account: Option<usize>,
    ) -> HandlerResult {
        self.record(format!("telethon {from} {account:?}"))
    }
    async fn backup(&mut self, ctx: Context<'_>) -> HandlerResult {
        self.seen = ctx.env.values().clone();
        if let Some(ids) = ctx.env.get("CHAT_IDS") {
            assert!(!ctx.config.media.download_media);
            assert!(!ctx.config.verify_media);
            assert!(!ctx.config.sync_deletions_edits);
            assert!(ctx.config.filters.chat_ids.contains(&ids.parse().unwrap()));
        }
        self.record("backup")
    }
    async fn schedule(&mut self, _: Context<'_>) -> HandlerResult {
        self.record("schedule")
    }
    async fn listener(&mut self, _: Context<'_>) -> HandlerResult {
        self.record("listener")
    }
    async fn export(&mut self, _: Context<'_>, a: Export, w: Window) -> HandlerResult {
        self.record(format!(
            "export {} {:?} {:?} {:?}",
            a.output,
            a.chat_id,
            w.start.is_some(),
            w.end.is_some()
        ))
    }
    async fn export_chat(
        &mut self,
        _: Context<'_>,
        a: ExportChat,
        _: Window,
        html: Option<Html>,
    ) -> HandlerResult {
        self.record(format!(
            "chat {} {:?} {} {} {}",
            a.chat,
            a.account,
            html.is_some(),
            a.output.unwrap_or_default(),
            a.force
        ))
    }
    async fn stats(&mut self, _: Context<'_>) -> HandlerResult {
        self.record("stats")
    }
    async fn status(&mut self, ctx: Context<'_>, json: bool) -> HandlerResult<bool> {
        self.seen = ctx.env.values().clone();
        self.record(format!("status {json}"))?;
        Ok(!self.unhealthy)
    }
    async fn check_media(
        &mut self,
        _: Context<'_>,
        repair: bool,
        id: Option<i64>,
    ) -> HandlerResult<MediaReport> {
        self.record(format!("media {repair} {id:?}"))?;
        Ok(MediaReport {
            missing_files: 1,
            ..Default::default()
        })
    }
    async fn list_chats(&mut self, _: Context<'_>) -> HandlerResult {
        self.record("list")
    }
    async fn import(&mut self, _: Context<'_>, a: Import) -> HandlerResult {
        self.record(format!(
            "import {} {:?} {} {} {}",
            a.path, a.chat_id, a.dry_run, a.skip_media, a.merge
        ))
    }
    async fn fill_gaps(&mut self, ctx: Context<'_>, id: Option<i64>) -> HandlerResult {
        self.record(format!("gaps {id:?} {}", ctx.config.gap_threshold))
    }
    async fn merge(&mut self, _: Context<'_>, a: Merge) -> HandlerResult {
        if let Some(message) = &self.merge_fails {
            return Err(Failure::Failed(message.clone()));
        }
        self.record(format!(
            "merge {} {:?} {:?} {} {}",
            a.source, a.source_media, a.account, a.add_missing_parents, a.dry_run
        ))
    }
    async fn reclassify_round_videos(
        &mut self,
        _: Context<'_>,
        id: Option<i64>,
        dry: bool,
    ) -> HandlerResult {
        self.record(format!("round {id:?} {dry}"))
    }
    async fn backfill_details(
        &mut self,
        _: Context<'_>,
        id: Option<i64>,
        apply: bool,
    ) -> HandlerResult<Option<u64>> {
        self.record(format!("details {id:?} {apply}"))?;
        Ok(self.flood)
    }
}

struct Fixture {
    root: TempDir,
    values: BTreeMap<String, String>,
    dotenv: Option<PathBuf>,
    handler: Recorder,
}

impl Fixture {
    fn new(extra: &[(&str, &str)]) -> Self {
        let root = tempdir().unwrap();
        let backup = root.path().join("backups");
        let session = root.path().join("session");
        let values = [
            ("BACKUP_PATH", backup.to_str().unwrap()),
            ("SESSION_DIR", session.to_str().unwrap()),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        Self {
            root,
            values,
            dotenv: None,
            handler: Recorder::default(),
        }
    }
    /// A new one for each run, which consumes it.
    fn env(&self) -> Environment {
        match &self.dotenv {
            Some(folder) => Environment::with_dotenv(self.values.clone(), folder),
            None => Environment::from_map(self.values.clone()),
        }
    }
    fn set(&mut self, key: &str, value: &str) {
        self.values.insert(key.into(), value.into());
    }
    fn seen(&self, key: &str) -> Option<&str> {
        self.handler.seen.get(key).map(String::as_str)
    }
    fn capture(&mut self, name: &str, args: &[&str]) -> (u8, String, String) {
        let (mut out, mut err) = (vec![], vec![]);
        let code = block_on(run(
            name,
            args.iter().copied(),
            self.env(),
            &mut self.handler,
            &mut out,
            &mut err,
        ));
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }
    fn expect(&mut self, name: &str, args: &[&str], code: u8) -> (String, String) {
        let (got, out, err) = self.capture(name, args);
        assert_eq!(got, code, "{name} {args:?}: {out} {err}");
        (out, err)
    }
}

const LOGIN: &[(&str, &str)] = &[
    ("TELEGRAM_API_ID", "42"),
    ("TELEGRAM_API_HASH", "fixture"),
    ("TELEGRAM_PHONE", "fixture-phone"),
];

#[test]
fn dispatch_every_command() {
    let mut f = Fixture::new(LOGIN);
    f.handler.rows = 2;
    let mut container = Fixture::new(&[LOGIN, &[("TA_CONTAINER_MIGRATE", "1")]].concat());
    container.handler.rows = 2;
    for (input, expected) in [
        ("auth --qr", "auth true 1"),
        (
            "auth import-telethon --from data/session/telegram_backup.session",
            "telethon data/session/telegram_backup.session None",
        ),
        (
            "auth import-telethon --account 2 --from=two.session",
            "telethon two.session Some(2)",
        ),
        ("backup", "layout,backup"),
        ("schedule", "layout,schedule"),
        (
            "export -o - -c -10 -s 2026-01-01 -e 2026-02-01 --changed-since 2026-01-04",
            "export - Some(-10) true true",
        ),
        (
            "export-chat --chat=-ref --format html --account 4 --media gif,file --max-file-mb 3900 --no-players --from 2026-01-01 --to 2026-01-01 --changed-since 2026-01-01 -o chat.zip --force",
            "chat -ref Some(4) true chat.zip true",
        ),
        ("stats", "stats"),
        ("status --json", "status true"),
        ("check-media --repair -c -8", "media true Some(-8)"),
        ("list-chats", "list"),
        (
            "import -p ./folder --chat-id -123 --dry-run --skip-media --merge",
            "import ./folder Some(-123) true true true",
        ),
        ("fill-gaps -c -50 -t 0", "gaps Some(-50) 0"),
        ("migrate", "migrate default"),
        (
            "merge --source db --source-media media --account 04 --add-missing-parents --dry-run",
            r#"merge db Some("media") Some("04") true true"#,
        ),
        (
            "reclassify-round-videos -c -80 --dry-run",
            "round Some(-80) true",
        ),
        (
            "backfill-details --chat-id=+1_000 --apply",
            "details Some(1000) true",
        ),
        (
            "backfill-topics -c -1001234567890",
            "reset -1001234567890,layout,backup",
        ),
    ] {
        f.handler.calls.clear();
        let args = input.split_whitespace().collect::<Vec<_>>();
        let (out, err) = f.expect(BIN, &args, 0);
        assert_eq!(f.handler.calls.join(","), expected, "{input}");
        assert!(!err.contains("fixture"));
        if input == "migrate" {
            assert_eq!(out, "Database schema is up to date.\n");
        }

        container.handler.calls.clear();
        let (stdout, stderr) = container.expect(BIN, &args, 0);
        assert_eq!(stdout, out, "{input}");
        let implicit = !matches!(args[0], "auth" | "migrate");
        assert_eq!(stderr.contains("Database schema is up to date."), implicit);
        if implicit {
            f.handler.calls.insert(0, "migrate default".into());
        }
        assert_eq!(container.handler.calls, f.handler.calls, "{input}");
    }
    container.handler.calls.clear();
    container.expect("telegram_archive.config", &[], 0);
    assert!(container.handler.calls.is_empty());
    container.expect("telegram_archive.listener", &[], 0);
    assert_eq!(container.handler.calls, ["migrate default", "listener"]);
}

#[test]
fn help_and_legacy_aliases_are_lazy() {
    let mut f = Fixture::new(&[("TELEGRAM_API_ID", "malformed")]);
    let (root, err) = f.expect(BIN, &[], 0);
    assert!(root.contains("usage: archive-tg"), "{root}");
    assert!(root.contains("Archive-TG"));
    assert!(root.contains("telegram-archive"));
    assert!(err.is_empty());
    for name in [
        "telegram-archive",
        "telegram_archive",
        "telegram_archive.__main__",
        "src",
        "src.__main__",
    ] {
        let (out, err) = f.expect(name, &["--help"], 0);
        assert_eq!(out, root);
        assert_eq!(
            err.matches("the 'src' module name is deprecated").count(),
            usize::from(name.starts_with("src"))
        );
    }
    for command in Cli::command().get_subcommands() {
        let cmd = command.get_name();
        assert!(
            root.lines()
                .any(|line| line.split_whitespace().next() == Some(cmd)),
            "missing command in help: {cmd}"
        );
        for flag in ["-h", "--help"] {
            let (out, err) = f.expect(BIN, &[cmd, flag], 0);
            assert!(out.contains(&format!("usage: archive-tg {cmd}")), "{out}");
            assert!(err.is_empty());
        }
    }
    let (_, err) = f.expect("src", &["no-such-command"], 2);
    assert!(err.contains("invalid choice"), "{err}");
    assert!(!f.root.path().join("backups").exists());
    assert!(f.handler.calls.is_empty());
}

#[test]
fn help_describes_native_commands_and_docker_setup() {
    let mut f = Fixture::new(&[]);
    let (help, _) = f.expect(BIN, &["--help"], 0);
    for item in [
        "archive-tg auth import-telethon --from",
        "--env-file .env --env-file telegram.env",
        "drumsergio/telegram-archive:10.0.0 archive-tg auth",
        "drumsergio/telegram-archive:10.0.0 archive-tg schedule",
    ] {
        assert!(help.contains(item), "missing from top-level help: {item}");
    }
    assert!(!help.contains("python -m"));
}

/// export_backup.py:223, listener.py:2821, scheduler.py:996, setup_auth.py:380.
#[test]
fn the_last_error_of_a_command_is_a_line_of_its_log() {
    for (program, args, name) in [
        (BIN, &["schedule"][..], "scheduler"),
        ("telegram_archive.listener", &[], "listener"),
        (BIN, &["auth"], "setup_auth"),
        (
            "telegram_archive.export_backup",
            &["stats"],
            "export_backup",
        ),
    ] {
        let mut f = Fixture::new(LOGIN);
        f.handler.ends = Some("fixture ended");
        let log = ta_say::capture();
        let (_, err) = f.expect(program, args, 1);
        let mut lines = log.take();
        lines.retain(|l| l.starts_with("ERROR"));
        assert_eq!(lines.len(), 1, "{program} {args:?}: {lines:?}");
        let start = format!("ERROR - telegram_archive.{name} - ");
        assert!(lines[0].starts_with(&start), "{lines:?}");
        assert!(lines[0].ends_with("fixture ended"), "{lines:?}");
        assert!(!err.contains("fixture ended"), "{err}");
    }
    // 9.x prints the end of these on stderr, and so does v10.
    let mut f = Fixture::new(LOGIN);
    f.handler.ends = Some("fixture ended");
    let (_, err) = f.expect(BIN, &["stats"], 1);
    assert!(err.ends_with("\nStats failed: fixture ended\n"), "{err}");
}

#[test]
fn parser_errors_precede_configuration() {
    let mut f = Fixture::new(&[]);
    for input in [
        "help",
        "--version",
        "backup --data-dir .",
        "listener",
        "config",
        "viewer",
        "exp",
        "auth --qr=no",
        "auth import-telethon",
        "auth --qr import-telethon --from a.session",
        "auth import-telethon --from a.session --account x",
        "status -j",
        "export",
        "export -o",
        "export --output - -c 1__0",
        "export-chat",
        "export-chat --chat -ref",
        "export-chat --chat a --format pdf",
        "export-chat --chat x --account label",
        "export-chat --cha x",
        "import",
        "merge",
        "backfill-topics",
        "fill-gaps --threshold one",
    ] {
        let (out, err) = f.expect(BIN, &input.split_whitespace().collect::<Vec<_>>(), 2);
        assert!(out.is_empty());
        assert!(err.contains("usage:") && err.contains("error:"), "{err}");
    }
    assert!(f.handler.calls.is_empty());
    assert!(!f.root.path().join("backups").exists());
}

#[test]
fn nested_auth_help_names_its_options() {
    let mut f = Fixture::new(LOGIN);
    let (out, _) = f.expect(BIN, &["auth", "import-telethon", "--help"], 0);
    assert!(out.contains("--from") && out.contains("--account"), "{out}");
    assert!(f.handler.calls.is_empty());
}

#[test]
fn aliases_repeats_and_defaults() {
    let mut f = Fixture::new(LOGIN);
    for (input, expected) in [
        ("auth", "auth false 1"),
        ("auth --q --qr", "auth true 1"),
        ("status", "status false"),
        (
            "export --out a -ob --chat-id 1 -c-3",
            "export b Some(-3) false false",
        ),
        ("export-chat --chat -10042", "chat -10042 None false  false"),
        ("import --pa dir", "import dir None false false false"),
        ("merge --source db", "merge db None None false false"),
        ("fill-gaps", "gaps None 50"),
        ("fill-gaps --thres 4 -t -2", "gaps None -2"),
        ("backfill-details", "details None false"),
        ("reclassify-round-videos", "round None false"),
    ] {
        f.expect(BIN, &input.split_whitespace().collect::<Vec<_>>(), 0);
        assert_eq!(f.handler.calls.last().unwrap(), expected);
    }
}

#[test]
fn data_dir_precedence_and_creation() {
    let mut f = Fixture::new(&[("DB_PATH", "fixed"), ("DATABASE_PATH", "explicit")]);
    let dir = f
        .root
        .path()
        .join("nested")
        .join("absent")
        .join("..")
        .join("data");
    let text = dir.to_str().unwrap();
    f.expect(BIN, &["--data-dir", text, "export", "-h"], 0);
    f.expect(BIN, &["--data-dir", text, "import"], 2);
    assert!(!f.root.path().join("nested").exists());
    f.expect(BIN, &["--data", text], 0);
    let resolved = resolved(f.root.path()).join("nested/data");
    for sub in ["backups", "session"] {
        assert!(resolved.join(sub).is_dir());
    }
    assert!(f.handler.calls.is_empty());
    f.expect(BIN, &["--data", text, "migrate"], 0);
    for (key, sub) in [("BACKUP_PATH", "backups"), ("SESSION_DIR", "session")] {
        assert_eq!(Path::new(f.seen(key).unwrap()), resolved.join(sub));
    }
    assert_eq!(f.seen("DB_PATH"), Some("fixed"));
    assert_eq!(f.seen("DATABASE_PATH"), Some("explicit"));
    f.expect(BIN, &["--data-dir", "", "migrate"], 0);
    assert_eq!(f.handler.seen, f.values);
    f.handler.calls.clear();
    let file = f.root.path().join("file");
    fs::write(&file, "").unwrap();
    f.expect(BIN, &["--data-dir", file.to_str().unwrap(), "migrate"], 1);
    assert!(f.handler.calls.is_empty());
}

#[test]
fn launcher_migration_runs_before_every_command_but_auth() {
    // 9.14.2's entrypoint migrates before every command but auth, and a
    // failed migration stops the command (scripts/entrypoint.sh:17-23,
    // :585-588). Reads and previews are no exception.
    for input in [
        "import -p ./folder --chat-id -123 --dry-run",
        "merge --source db --dry-run",
        "export -o -",
        "export-chat --chat=-ref -o chat.zip",
        "stats",
        "status",
        "list-chats",
        "check-media",
        "reclassify-round-videos --dry-run",
        "backfill-details",
        "import -p ./folder --chat-id -123",
        "merge --source db",
        "backup",
        "fill-gaps",
        "check-media --repair",
        "reclassify-round-videos",
        "backfill-details --apply",
    ] {
        let mut f = Fixture::new(&[LOGIN, &[("TA_CONTAINER_MIGRATE", "1")]].concat());
        f.handler.rows = 2;
        f.handler.migrate_fails = true;
        let args = input.split_whitespace().collect::<Vec<_>>();
        let (code, _, _) = f.capture(BIN, &args);
        assert_eq!(code, 1, "{input}");
        assert_eq!(f.handler.calls.len(), 1, "{input}: {:?}", f.handler.calls);
        assert!(f.handler.calls[0].starts_with("migrate"), "{input}");
    }
}

#[test]
fn a_short_flag_cluster_reads_on_like_argparse() {
    // argparse reads -hoout=path as -h -o out=path, so help wins. A value
    // given to the flag itself, or an unknown option in the cluster, is
    // still refused.
    let mut f = Fixture::new(LOGIN);
    for (name, args) in [
        (BIN, &["export", "-hoout=path"][..]),
        ("src.export_backup", &["export", "-hoout=path"][..]),
        (BIN, &["export", "-ho", "out"][..]),
        // argparse 3.14 ends the cluster at an unknown letter.
        (BIN, &["export", "-hx"][..]),
    ] {
        let (out, _) = f.expect(name, args, 0);
        assert!(out.starts_with("usage: "), "{args:?}: {out}");
    }
    assert!(f.handler.calls.is_empty());
    for (args, error) in [
        (
            &["export", "-h=value"][..],
            "argument -h/--help: ignored explicit argument 'value'",
        ),
        (
            &["export", "-ho"][..],
            "argument -o/--output: expected one argument",
        ),
    ] {
        let (_, err) = f.expect(BIN, args, 2);
        assert!(err.contains(error), "{args:?}: {err}");
    }
}

/// A data directory as the launcher sets it: canonical, and on Windows in the
/// plain form 9.14.2's `Path.resolve()` gives, without the `\\?\` prefix.
fn resolved(dir: &Path) -> PathBuf {
    let canonical = dir.canonicalize().unwrap();
    let path = canonical.to_str().unwrap();
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{share}"));
    }
    match path.strip_prefix(r"\\?\") {
        Some(plain) => PathBuf::from(plain),
        None => canonical,
    }
}

#[test]
fn implicit_migration_requires_an_explicit_launcher_setting() {
    let unmigrated =
        |f: &Fixture| f.handler.calls.len() == 1 && f.handler.calls[0].starts_with("gaps ");
    for value in ["", "0", "true"] {
        let mut f = Fixture::new(&[LOGIN, &[("TA_CONTAINER_MIGRATE", value)]].concat());
        f.expect(BIN, &["fill-gaps"], 0);
        assert!(unmigrated(&f), "{:?}", f.handler.calls);
    }
    let mut f = Fixture::new(LOGIN);
    fs::write(
        f.root.path().join(".env"),
        "TA_CONTAINER_MIGRATE=1\nDATABASE_PATH=${BACKUP_PATH}/custom.db\n",
    )
    .unwrap();
    f.dotenv = Some(f.root.path().into());
    f.expect(BIN, &["fill-gaps"], 0);
    assert!(unmigrated(&f), "{:?}", f.handler.calls);

    let mut container = Fixture::new(&[LOGIN, &[("TA_CONTAINER_MIGRATE", "1")]].concat());
    container.dotenv = Some(f.root.path().into());
    let dir = container.root.path().join("chosen");
    container.expect(BIN, &["--data", dir.to_str().unwrap(), "fill-gaps"], 0);
    // The dotenv value joins with `/`, so the data directory must be plain.
    let db = format!("{}/custom.db", resolved(&dir).join("backups").display());
    assert_eq!(container.handler.calls[0], format!("migrate {db}"));
    assert!(container.handler.calls[1].starts_with("gaps "));
}

#[test]
fn migration_skips_config_but_sees_dotenv_and_cli_overrides() {
    let mut f = Fixture::new(&[("EMPTY", ""), ("TELEGRAM_API_ID", "bad")]);
    let dir = f.root.path().join("child");
    fs::create_dir(&dir).unwrap();
    fs::write(
        f.root.path().join(".env"),
        r#"
# fixture only
BACKUP_PATH=ignored
export STEM="db name"
DATABASE_PATH='${BACKUP_PATH}/${STEM}.sqlite'
EMPTY=value
REFERENCE=${EMPTY:-fallback} # masked
FALLBACK=${UNSET:-yes}
"#,
    )
    .unwrap();
    f.dotenv = Some(dir.clone());
    f.expect(BIN, &["--data-dir", dir.to_str().unwrap(), "migrate"], 0);
    assert_eq!(f.seen("EMPTY"), Some(""));
    assert_eq!(f.seen("REFERENCE"), Some(""));
    assert_eq!(f.seen("FALLBACK"), Some("yes"));
    assert_eq!(
        f.handler.calls,
        [format!(
            "migrate {}/db name.sqlite",
            resolved(&dir).join("backups").display()
        )]
    );
    f.expect(BIN, &["stats"], 1);
    assert_eq!(f.handler.calls.len(), 1);
}

#[test]
fn direct_modules_and_restricted_export_parser() {
    let mut f = Fixture::new(LOGIN);
    for (name, call) in [
        ("src.setup_auth", "auth false 1"),
        ("telegram_archive.telegram_backup", "backup"),
        ("src.scheduler", "schedule"),
        ("telegram_archive.listener", "listener"),
    ] {
        let (_, err) = f.expect(name, &["--qr"], 0);
        assert_eq!(f.handler.calls.last().unwrap(), call);
        assert_eq!(
            err.contains("ENABLE_LISTENER enabled"),
            matches!(call, "listener" | "schedule")
        );
    }
    let (help, _) = f.expect("src.export_backup", &[], 0);
    assert!(help.contains("export") && help.contains("list-chats") && help.contains("stats"));
    assert!(!help.contains("--data-dir"));
    for argv in [
        &["--data-dir", "data", "stats"][..],
        &["auth"],
        &["export-chat", "--chat", "a"],
    ] {
        f.expect("src.export_backup", argv, 2);
    }
    f.expect("src.export_backup", &["export", "-o", "out"], 0);
    assert_eq!(
        f.handler.calls.last().unwrap(),
        "export out None false false"
    );
    f.expect("telegram_archive.export_backup", &["list-chats"], 0);
    f.expect("src.export_backup", &["stats"], 0);
    let (_, err) = f.expect("src.config", &[], 0);
    assert!(err.contains("Phone configured: True"));
    assert!(!err.contains("fixture-phone"));
    let mut invalid = Fixture::new(&[("CHAT_TYPES", "invalid")]);
    let (out, _) = invalid.expect("telegram_archive.config", &[], 0);
    assert!(out.contains("Configuration error:"));
    let mut off = Fixture::new(&[LOGIN, &[("ENABLE_LISTENER", "false")]].concat());
    off.expect("src.listener", &[], 0);
    assert_eq!(off.handler.calls, ["listener"]);
}

#[test]
fn validate_credentials_only_on_telegram_paths() {
    let mut f = Fixture::new(&[]);
    for cmd in [
        "auth",
        "backup",
        "schedule",
        "reclassify-round-videos",
        "backfill-details",
        "fill-gaps",
    ] {
        f.expect(BIN, &[cmd], 1);
    }
    f.expect("src.listener", &[], 1);
    assert!(f.handler.calls.is_empty());
    for cmd in ["stats", "list-chats", "status"] {
        f.expect(BIN, &[cmd], 0);
    }
    f.expect(BIN, &["merge", "--source", "x"], 0);
    let mut invalid = Fixture::new(&[("ENABLE_LISTENER", "sometimes")]);
    let (_, err) = invalid.expect(BIN, &["stats"], 1);
    assert!(err.contains("ENABLE_LISTENER"));
    let (_, err) = invalid.expect(BIN, &["check-media"], 1);
    assert!(!err.contains("ENABLE_LISTENER"));
    let mut indexed = Fixture::new(&[
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "fixture"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "fixture-phone"),
    ]);
    indexed.expect(BIN, &["auth"], 0);
    let mut missing = Fixture::new(&[("TG_ACCOUNT_1_LABEL", "fixture-label")]);
    let (_, err) = missing.expect(BIN, &["status"], 1);
    assert!(!err.contains("fixture-label"));
    assert!(missing.handler.calls.is_empty());
}

// 9.x #716: a refused run changes nothing. The cursor reset is the handler's
// last step before its backup, after the settings and credentials were
// checked; the handler holds every account's store before it resets.
#[test]
fn topic_reset_waits_for_valid_settings_and_stops_on_no_match() {
    let topics = [("VERIFY_MEDIA", "true"), ("DOWNLOAD_MEDIA", "true")];
    let mut invalid = Fixture::new(&[&topics[..], LOGIN, &[("BATCH_SIZE", "bad")]].concat());
    invalid.handler.rows = 1;
    let (_, err) = invalid.expect(BIN, &["backfill-topics", "-c", "-6"], 1);
    assert!(
        err.contains("Topic backfill failed") && err.contains("BATCH_SIZE"),
        "{err}"
    );
    assert!(invalid.handler.calls.is_empty());
    let mut anonymous = Fixture::new(&topics);
    anonymous.handler.rows = 1;
    anonymous.expect(BIN, &["backfill-topics", "-c", "-6"], 1);
    assert!(anonymous.handler.calls.is_empty());
    let mut f = Fixture::new(&[&topics[..], LOGIN].concat());
    let (out, _) = f.expect(BIN, &["backfill-topics", "-c", "-5"], 1);
    assert_eq!(out, "Chat not found.\n");
    assert_eq!(f.handler.calls, ["reset -5"]);
}

// Review 4898419344: the overlay covers the reset and its follow-up backup.
#[test]
fn topic_overrides_cover_the_follow_up_backup() {
    let mut extra = vec![("DOWNLOAD_MEDIA", "true"), ("VERIFY_MEDIA", "true")];
    extra.extend_from_slice(LOGIN);
    let mut f = Fixture::new(&extra);
    f.expect(BIN, &["backup"], 0);
    assert_eq!(f.handler.seen, f.values);
    f.handler.rows = 1;
    // Recorder::backup asserts the overlay while CHAT_IDS is visible.
    f.expect(BIN, &["backfill-topics", "-c", "-6"], 0);
    assert_eq!(f.seen("CHAT_IDS"), Some("-6"));
    assert_eq!(
        f.handler.calls,
        ["layout", "backup", "reset -6", "layout", "backup"]
    );
}

#[test]
fn missing_handler_never_claims_success() {
    struct Empty;
    impl Handlers for Empty {}
    let f = Fixture::new(LOGIN);
    for args in [
        &["migrate"][..],
        &["stats"],
        &["backup"],
        &["backfill-topics", "-c", "10"],
    ] {
        let (mut out, mut err) = (vec![], vec![]);
        let code = block_on(run(
            BIN,
            args.iter().copied(),
            f.env(),
            &mut Empty,
            &mut out,
            &mut err,
        ));
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(String::from_utf8(err).unwrap().contains("unavailable"));
    }
}

#[test]
fn health_and_partial_report_exit_codes() {
    let mut f = Fixture::new(LOGIN);
    f.handler.unhealthy = true;
    f.expect(BIN, &["status", "--json"], 1);
    f.expect(BIN, &["check-media"], 1);
    f.expect(BIN, &["check-media", "--repair"], 0);
    f.handler.flood = Some(2);
    f.expect(BIN, &["backfill-details"], 1);
    f.handler.flood = Some(0);
    f.expect(BIN, &["backfill-details", "--apply"], 0);
    let report = MediaReport {
        media_root_not_visible: true,
        ..Default::default()
    };
    assert!(report.failed(true) && report.failed(false));
    let report = MediaReport {
        recover_failed: 1,
        ..Default::default()
    };
    assert!(report.failed(true) && !report.failed(false));
    let report = MediaReport {
        dimensions_fill_failed: 1,
        ..Default::default()
    };
    assert!(report.failed(true) && !report.failed(false));
    let report = MediaReport {
        truncated: 1,
        ..Default::default()
    };
    assert!(!report.failed(true) && report.failed(false));
}

#[test]
fn export_error_codes_and_boundaries() {
    let mut f = Fixture::new(&[]);
    for pair in [
        ["--end-date", "2026-02-29"],
        ["--start-date", "2025-01-01T10:00"],
        ["--changed-since", ""],
        ["--changed-since", "0001-01-01T00:00:00+01:00"],
    ] {
        f.expect(BIN, &["export", "-o", "-", pair[0], pair[1]], 1);
    }
    for options in [
        &["--media", ""][..],
        &["--max-file-mb", "1"],
        &["--no-players"],
        &["--format", "html", "-o", "-"],
        &["--format", "html", "--media", "Photo"],
        &["--format", "html", "--max-file-mb", "0"],
        &["--format", "html", "--max-file-mb", "3901"],
        &["--format", "html", "--max-file-mb", "00001"],
        &["--format", "html", "--max-file-mb", "+1"],
        &["--changed-since", "bad"],
        &["--from", "2025-02-29"],
        &["--to", " yesterday "],
        &["--from", "2026-01-02", "--to", "2026-01-01"],
    ] {
        let (_, err) = f.expect(
            BIN,
            &[&["export-chat", "--chat", "name"][..], options].concat(),
            2,
        );
        assert!(err.contains("Export refused:"), "{err}");
    }
    assert!(f.handler.calls.is_empty());
    f.expect(BIN, &["export-chat", "--chat", "x", "--output", "-"], 0);
    f.expect(
        BIN,
        &["export", "-o", "-", "-s", "2025-2-1", "-e", "2025-1-1"],
        0,
    );
}

#[test]
fn single_chat_normalizes_dates_and_html_options() {
    let Some(Command::ExportChat(args)) = parse([
        "export-chat",
        "--chat",
        "x",
        "--from",
        "2026-01-01T01:30:00+02:00",
        "--to",
        "2026-01-01",
        "--changed-since",
        " 2025-02-03 12:15:00Z ",
        "--format",
        "html",
        "--media",
        "gif, file,,gif ",
        "--no-players",
        "--max-file-mb",
        "0001",
    ])
    .unwrap()
    .command
    else {
        panic!()
    };
    let window = args.window().unwrap();
    let start = window.start.unwrap();
    assert_eq!(start.date().to_string(), "2025-12-31");
    assert_eq!(start.as_hms(), (23, 30, 0));
    assert_eq!(window.end.unwrap().date().to_string(), "2026-01-02");
    assert_eq!(window.changed_since.unwrap().as_hms(), (12, 15, 0));
    let html = args.html().unwrap().unwrap();
    assert_eq!(html.media.into_iter().collect::<Vec<_>>(), ["file", "gif"]);
    assert_eq!(html.max_file_bytes, 1024 * 1024);
    assert!(!html.players);
    let Some(Command::ExportChat(args)) = parse([
        "export-chat",
        "--chat",
        "@fixture",
        "--format",
        "html",
        "--to",
        "9999-12-31",
    ])
    .unwrap()
    .command
    else {
        panic!()
    };
    let html = args.html().unwrap().unwrap();
    assert_eq!(html.max_file_bytes, 50 * 1024 * 1024);
    assert!(html.players && html.media.is_empty());
    // Review 6312756210 (export.rs:103): no exclusive maximum cutoff.
    assert_eq!(args.window().unwrap().end, None);
}

fn chat_window(range: &[&str]) -> Result<Window, Failure> {
    let mut argv = vec!["export-chat", "--chat", "x"];
    argv.extend_from_slice(range);
    let Some(Command::ExportChat(args)) = parse(argv).unwrap().command else {
        panic!()
    };
    args.window()
}

// Review 6312756210 (export.rs:97, 103): date-only bounds are found by
// parsing; explicit timestamps, midnight included, stay exclusive.
#[test]
fn single_chat_upper_date_forms() {
    let end = |to: &str| chat_window(&["--to", to]).unwrap().end;
    let at = |text: &str| {
        Some(
            time::PrimitiveDateTime::parse(
                text,
                &time::format_description::well_known::Iso8601::DEFAULT,
            )
            .unwrap(),
        )
    };
    assert_eq!(end("20240105"), at("2024-01-06T00:00:00"));
    assert_eq!(end("2024-01-05"), at("2024-01-06T00:00:00"));
    assert_eq!(end("2024-01-05T00:00:00"), at("2024-01-05T00:00:00"));
    assert_eq!(end("9999-12-31"), None);
    assert_eq!(end("99991231"), None);
    assert_eq!(
        end("9999-12-31T23:59:59.999999"),
        at("9999-12-31T23:59:59.999999")
    );
    // The last microsecond is inside a bare final day.
    let window =
        chat_window(&["--from", "9999-12-31T23:59:59.999999", "--to", "9999-12-31"]).unwrap();
    assert_eq!(window.start, at("9999-12-31T23:59:59.999999"));
    assert_eq!(window.end, None);
    assert!(chat_window(&["--from", "2024-01-05T12:00:00", "--to", "20240105"]).is_ok());
    assert!(chat_window(&["--from", "2024-01-05", "--to", "2024-01-05T00:00:00"]).is_err());
}

#[test]
fn argparse_option_boundaries() {
    let mut f = Fixture::new(&[]);
    for args in [
        &["--bad", "--help"][..],
        &["export", "--wat", "-h"],
        &["merge", "--source", "1", "--he"],
        &["export", "-o", "-", "--help"],
    ] {
        let (out, _) = f.expect(BIN, args, 0);
        assert!(out.contains("usage:"));
    }
    f.expect(BIN, &["--"], 2);
    f.expect(BIN, &["stats", "--"], 2);
    f.expect(BIN, &["--data-dir", "--", "stats"], 2);
    f.expect(BIN, &["--", "stats"], 0);
    f.expect(BIN, &["export", "--out", "-1a", "-c", "-1_000"], 0);
    assert_eq!(
        f.handler.calls,
        ["stats", "export -1a Some(-1000) false false"]
    );
    let Some(Command::Export(args)) = parse(["export", "-o", "-", "-c", "9223372036854775808"])
        .unwrap()
        .command
    else {
        panic!()
    };
    assert_eq!(
        args.chat_id.as_ref().unwrap().to_string(),
        "9223372036854775808"
    );
    assert!(optional_id(args.chat_id.as_ref()).is_err());
    assert_eq!(optional_id(None).unwrap(), None);
}

// Review 6312756210 (args.rs:236-240): int() accepts Unicode decimal
// digits, attached or separate, under the same digit limit.
#[test]
fn unicode_decimal_chat_ids() {
    let mut f = Fixture::new(&[]);
    f.expect(
        BIN,
        &[
            "export",
            "-o",
            "out.json",
            "--chat-id=-\u{661}\u{662}\u{663}",
        ],
        0,
    );
    f.expect(
        BIN,
        &[
            "export",
            "-o",
            "out.json",
            "--chat-id",
            "-\u{661}\u{662}\u{663}",
        ],
        0,
    );
    f.expect(
        BIN,
        &[
            "export",
            "-o",
            "out.json",
            "-c",
            "\u{661}_\u{660}\u{660}\u{660}",
        ],
        0,
    );
    assert_eq!(
        f.handler.calls,
        [
            "export out.json Some(-123) false false",
            "export out.json Some(-123) false false",
            "export out.json Some(1000) false false",
        ]
    );
    let chat = |digits: String| parse(["export", "-o", "-", "-c", digits.as_str()]);
    assert!(chat("\u{661}".repeat(4300)).is_ok());
    assert!(chat("\u{661}".repeat(4301)).is_err());
    assert!(chat("1".repeat(4301)).is_err());
    // Not decimal digits: superscripts and Roman numerals stay invalid.
    assert!(chat("\u{b9}".into()).is_err());
    assert!(chat("\u{2160}".into()).is_err());
}

// Review 4898419346: an unreadable .env stops the command.
#[test]
fn failed_dotenv_discovery_stops_the_command() {
    let mut f = Fixture::new(&[]);
    let path = f.root.path().join(".env");
    fs::write(&path, b"DATABASE_PATH=/synthetic/\xff.sqlite\n").unwrap();
    f.dotenv = Some(f.root.path().into());
    f.expect(BIN, &["migrate"], 1);
    assert!(f.handler.calls.is_empty());
    fs::write(&path, "DATABASE_PATH=/synthetic/one.sqlite\n").unwrap();
    f.expect(BIN, &["migrate"], 0);
    assert_eq!(f.handler.calls, ["migrate /synthetic/one.sqlite"]);
}

// A read-only archive at the head migrates without its optional indexes and
// says so on stderr, while stdout keeps its one line.
#[test]
fn migrate_writes_its_warnings_to_stderr() {
    let mut f = Fixture::new(&[]);
    let warning = "read-only archive: skipping 4 optional indexes; queries on the change feed will be slower (a, b, c, d)";
    f.handler.migrate_warnings = vec![warning.into()];
    let (out, err) = f.expect(BIN, &["migrate"], 0);
    assert_eq!(out, "Database schema is up to date.\n");
    assert_eq!(err.matches(warning).count(), 1, "{err}");
    f.handler.migrate_warnings.clear();
    let (_, err) = f.expect(BIN, &["migrate"], 0);
    assert!(!err.contains("read-only archive"), "{err}");
}

// Review 4898419348 and 6312756210 (environment.rs:117): an `=` in a comment
// is not an assignment, and padding never lets an unmatched quote through.
#[test]
fn dotenv_assignment_delimiter_and_quotes() {
    let mut f = Fixture::new(&[]);
    fs::write(
        f.root.path().join(".env"),
        "BACKUP_PATH # example=/archive\n'QUOTED=KEY' # note=1\nEMPTY_VALUE=\nPADDED=  \"23\"\nSPACED=\u{a0}'quoted'\nPLAIN=  value # note\nBATCH_SIZE=  \"unterminated\n",
    )
    .unwrap();
    f.values.clear();
    f.dotenv = Some(f.root.path().into());
    let (_, err) = f.expect(BIN, &["migrate"], 0);
    assert_eq!(err.matches("Ignored malformed .env entry").count(), 1);
    for (key, value) in [
        ("BACKUP_PATH", None),
        ("QUOTED=KEY", None),
        ("EMPTY_VALUE", Some("")),
        ("PADDED", Some("23")),
        ("SPACED", Some("quoted")),
        ("PLAIN", Some("value")),
        ("BATCH_SIZE", None),
    ] {
        assert_eq!(f.seen(key), value, "{key}");
    }
}

#[test]
fn disabled_and_enabled_dotenv() {
    let mut f = Fixture::new(&[("PYTHON_DOTENV_DISABLED", "yes")]);
    let path = f.root.path().join(".env");
    fs::write(&path, "DELETION_MODE=bad").unwrap();
    f.dotenv = Some(f.root.path().into());
    f.expect(BIN, &["status"], 0);
    assert_eq!(f.seen("DELETION_MODE"), None);
    let mut f = Fixture::new(&[]);
    let path = f.root.path().join(".env");
    fs::write(
        &path,
        "DEVICE=synthetic\nTELEGRAM_DEVICE_MODEL=\"${DEVICE} # model\"\nLOG_LEVEL=WARNING\n",
    )
    .unwrap();
    f.dotenv = Some(f.root.path().into());
    let (_, err) = f.expect(BIN, &["status"], 0);
    // The loader gives the same warning for this value in the binary.
    assert_eq!(
        err,
        "warning: TELEGRAM_DEVICE_MODEL contains an inline comment. Put the comment on its own line.\n"
    );
    assert_eq!(f.seen("TELEGRAM_DEVICE_MODEL"), Some("synthetic # model"));
}

#[test]
fn argparse_diagnostics_use_the_failing_parser_and_original_values() {
    const USAGE: &str =
        "usage: archive-tg [-h] [--version] [--env-file PATH] [--data-dir PATH] <command> ...\n";
    let mut f = Fixture::new(&[("TELEGRAM_API_ID", "invalid")]);
    for (args, expected) in [
        (&["--data-d", "--help"][..], format!("{USAGE}archive-tg: error: argument --data-dir: expected one argument\n")),
        (&["--bad", "stats", "--late", "one", "two"], format!("{USAGE}archive-tg: error: unrecognized arguments: --bad --late one two\n")),
        (&["status", "--", "--help"], format!("{USAGE}archive-tg: error: unrecognized arguments: -- --help\n")),
        (&["export", "--unknown"], "usage: archive-tg export [-h] -o OUTPUT [-c CHAT_ID] [-s START_DATE]\n                         [-e END_DATE] [--changed-since TIMESTAMP]\narchive-tg export: error: the following arguments are required: -o/--output\n".into()),
        (&["auth", "--q=no"], "usage: archive-tg auth [-h] [--qr | import-telethon --from PATH [--account N]]\narchive-tg auth: error: argument --qr: ignored explicit argument 'no'\n".into()),
        (&["fill-gaps", "--thres=1.5"], "usage: archive-tg fill-gaps [-h] [-c CHAT_ID] [-t THRESHOLD]\narchive-tg fill-gaps: error: argument -t/--threshold: invalid int value: '1.5'\n".into()),
        (&["fill-gaps", "-t", "1.5", "-c"], "usage: archive-tg fill-gaps [-h] [-c CHAT_ID] [-t THRESHOLD]\narchive-tg fill-gaps: error: argument -t/--threshold: invalid int value: '1.5'\n".into()),
    ] {
        let (out, err) = f.expect(BIN, args, 2);
        assert!(out.is_empty());
        assert_eq!(err, expected);
    }
    for (args, reason) in [
        (
            &["--f", "x", "--help"][..],
            "ambiguous option: --f could match --format, --from, --force",
        ),
        (
            &["--cha=a"],
            "ambiguous option: --cha=a could match --chat, --changed-since",
        ),
        (
            &["--chat", "a", "--format", "isn't"],
            "argument --format: invalid choice: \"isn't\" (choose from 'json', 'html')",
        ),
        (
            &["--account", "a\nb\t\r\\'\"\x01"],
            r#"argument --account: invalid int value: 'a\nb\t\r\\\'"\x01'"#,
        ),
    ] {
        let (_, err) = f.expect(BIN, &[&["export-chat"][..], args].concat(), 2);
        assert!(
            err.ends_with(&format!("archive-tg export-chat: error: {reason}\n")),
            "{err}"
        );
    }
    let (help, err) = f.expect(BIN, &["backup", "--he"], 0);
    assert_eq!(
        help,
        "usage: archive-tg backup [-h]\n\nExecute a one-time backup of all configured chats.\n\noptions:\n  -h, --help  show this help message and exit\n"
    );
    assert!(err.is_empty());
    assert!(f.handler.calls.is_empty());
    assert!(!f.root.path().join("session").exists());
}

#[test]
fn earlier_conversions_win_over_later_option_errors() {
    let mut f = Fixture::new(&[("TELEGRAM_API_ID", "invalid")]);
    for (entry, args, expected) in [
        (
            BIN,
            &["check-media", "-c", "bad", "--repair=yes"][..],
            "archive-tg check-media: error: argument -c/--chat-id: invalid int value: 'bad'",
        ),
        (
            BIN,
            &["export-chat", "--acc=bad", "--account", "2", "--f"],
            "archive-tg export-chat: error: argument --account: invalid int value: 'bad'",
        ),
        (
            BIN,
            &["export-chat", "--format", "xml", "--force=no"],
            "archive-tg export-chat: error: argument --format: invalid choice: 'xml' (choose from 'json', 'html')",
        ),
        (
            "telegram_archive.export_backup",
            &["export", "-c7", "--chat-id=bad", "--ch"],
            "python -m telegram_archive.export_backup export: error: argument -c/--chat-id: invalid int value: 'bad'",
        ),
        (
            "telegram_archive.export_backup",
            &["export", "--chat-id=bad", "-o"],
            "python -m telegram_archive.export_backup export: error: argument -c/--chat-id: invalid int value: 'bad'",
        ),
        (
            BIN,
            &["export-chat", "--account", "2", "--force=no"],
            "archive-tg export-chat: error: argument --force: ignored explicit argument 'no'",
        ),
    ] {
        let (out, err) = f.expect(entry, args, 2);
        assert!(out.is_empty());
        assert_eq!(err.lines().last(), Some(expected), "{args:?}");
    }
    let error = parse(["check-media", "-c", "bad", "--repair=yes"])
        .err()
        .unwrap();
    assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    assert!(matches!(
        error.get(clap::error::ContextKind::InvalidValue),
        Some(clap::error::ContextValue::String(value)) if value == "bad"
    ));
    assert!(f.handler.calls.is_empty());
}

#[test]
fn short_options_with_attached_spaces_keep_their_subcommand_boundaries() {
    let mut f = Fixture::new(&[]);
    for entry in [BIN, "telegram_archive.export_backup"] {
        f.expect(entry, &["export", "--out=old", "-omy file.json", "-c 7"], 0);
        assert_eq!(
            f.handler.calls.last().unwrap(),
            "export my file.json Some(7) false false"
        );
        let (_, err) = f.expect(entry, &["export", "-c", "-omy file.json"], 2);
        assert!(
            err.ends_with("argument -c/--chat-id: expected one argument\n"),
            "{err}"
        );
        f.expect(entry, &["export", "-o", "-unknown path"], 0);
        assert_eq!(
            f.handler.calls.last().unwrap(),
            "export -unknown path None false false"
        );
    }
}

#[cfg(unix)]
#[test]
fn unused_non_utf8_paths_do_not_block_overrides_or_nested_help() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let path = OsString::from_vec(b"dir-\xff".to_vec());
    let cli = parse([
        "--data".into(),
        path.clone(),
        "--data-dir=chosen".into(),
        "export".into(),
        "--out".into(),
        path.clone(),
        "-ofinal".into(),
    ])
    .unwrap();
    assert_eq!(cli.data_dir.as_deref(), Some("chosen"));
    let Some(Command::Export(args)) = cli.command else {
        panic!()
    };
    assert_eq!(args.output, "final");

    let error = parse([
        "--data-dir".into(),
        path.clone(),
        "import".into(),
        "-p".into(),
        path.clone(),
        "--he".into(),
    ])
    .err()
    .unwrap();
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    assert!(error.to_string().starts_with("usage: archive-tg import "));

    // An effective path must never silently change to one with replacement characters.
    let error = parse(["import".into(), "-pok".into(), "--pa".into(), path])
        .err()
        .unwrap();
    assert_eq!(error.kind(), clap::error::ErrorKind::InvalidUtf8);
}

#[test]
fn decimal_ids_and_thresholds_follow_python_integer_syntax() {
    let mut f = Fixture::new(LOGIN);
    f.expect(BIN, &["fill-gaps", "-c", "-７_٢𝟙", "--threshold= +३ "], 0);
    assert_eq!(f.handler.calls, ["gaps Some(-721) 3"]);
    for bad in ["²", "①", "Ⅶ", "７__٢", "７_", "_７", "＋７", "７.0"] {
        let (_, err) = f.expect(BIN, &["fill-gaps", "-t", bad], 2);
        assert!(
            err.ends_with(&format!("invalid int value: '{bad}'\n")),
            "{err}"
        );
    }
    let limit = "９".repeat(4300);
    assert!(parse(["check-media", "-c", &limit]).is_ok());
    assert!(parse(["check-media", "-c", &format!("{limit}0")]).is_err());
    assert_eq!(f.handler.calls.len(), 1);
}

#[test]
fn invalid_api_id_gives_guidance_without_echoing_input() {
    let mut f = Fixture::new(&[("TELEGRAM_API_ID", "fixture-typo")]);
    let (out, err) = f.expect(BIN, &["stats"], 1);
    assert!(out.is_empty());
    assert_eq!(
        err,
        "Stats failed: TELEGRAM_API_ID must be the numeric API ID from https://my.telegram.org/apps (it looks like a placeholder or typo is still in place)\n"
    );
    assert!(f.handler.calls.is_empty());
}

#[test]
fn migrate_status_reports_the_stamp_without_migrating() {
    let mut f = Fixture::new(&[]);
    let (out, _) = f.expect(BIN, &["migrate", "--status"], 0);
    assert_eq!(out, "Database schema revision: 001\n");
    assert_eq!(f.handler.calls, ["migration-status default"]);
    f.handler.calls.clear();
    f.expect(BIN, &["migrate"], 0);
    assert_eq!(f.handler.calls, ["migrate default"]);
}

#[test]
fn direct_run_prints_webhook_and_transcription_warnings_once() {
    let mut f = Fixture::new(&[
        ("EVENT_WEBHOOK_ENABLED", "true"),
        ("EVENT_WEBHOOK_URL", "notaurl"),
        ("TRANSCRIPTION_ENABLED", "true"),
        ("TRANSCRIPTION_URL", "notaurl"),
    ]);
    let (_, stderr) = f.expect(BIN, &["stats"], 0);
    assert_eq!(
        stderr
            .matches("EVENT_WEBHOOK_URL requires an HTTP(S) hostname - event webhook disabled")
            .count(),
        1,
        "expected webhook warning once on direct run:\n{stderr}"
    );
    assert_eq!(
        stderr
            .matches("TRANSCRIPTION_URL requires an HTTP(S) hostname, transcription disabled")
            .count(),
        1,
        "expected transcription warning once on direct run:\n{stderr}"
    );
}

const BAD_URLS: [(&str, &str); 4] = [
    ("EVENT_WEBHOOK_ENABLED", "true"),
    ("EVENT_WEBHOOK_URL", "notaurl"),
    ("TRANSCRIPTION_ENABLED", "true"),
    ("TRANSCRIPTION_URL", "notaurl"),
];
const URL_WARNINGS: [&str; 2] = [
    "EVENT_WEBHOOK_URL requires an HTTP(S) hostname - event webhook disabled",
    "TRANSCRIPTION_URL requires an HTTP(S) hostname, transcription disabled",
];

/// Each warning once, and all of them before `error`.
#[track_caller]
fn assert_warned_once_before(stderr: &str, error: &str) {
    let counts = URL_WARNINGS.map(|warning| stderr.matches(warning).count());
    assert_eq!(counts, [1, 1], "{stderr}");
    let end = stderr.find(error).unwrap_or_else(|| panic!("{stderr}"));
    for warning in URL_WARNINGS {
        assert!(stderr.find(warning).unwrap() < end, "{stderr}");
    }
}

#[test]
fn direct_run_warns_once_before_the_credential_error() {
    let mut f = Fixture::new(&BAD_URLS);
    // The second run is a new invocation, so it warns again, also once.
    for _ in 0..2 {
        let (_, stderr) = f.expect(BIN, &["backup"], 1);
        assert_warned_once_before(&stderr, "missing required Telegram credentials");
        assert!(f.handler.calls.is_empty());
    }
}

#[test]
fn direct_run_warns_once_before_a_folder_error() {
    let mut f = Fixture::new(&[]);
    let file = f.root.path().join("file");
    fs::write(&file, "").unwrap();
    let blocked = file.join("backups");
    for (key, value) in BAD_URLS {
        f.set(key, value);
    }
    f.set("BACKUP_PATH", blocked.to_str().unwrap());
    let (_, stderr) = f.expect(BIN, &["stats"], 1);
    assert_warned_once_before(&stderr, "Stats failed: ");
    assert!(f.handler.calls.is_empty());
}

// Settings the caller loaded and settings this crate reads give the same
// warnings: help none, a migration only those about the database.
#[test]
fn both_ways_to_start_report_the_warnings_that_apply() {
    use ta_config::v10::{Loaded, Role};
    let mut f = Fixture::new(&BAD_URLS);
    f.set("ENABLE_LISTENER", "false");
    f.set("DATABASE_URL", "sqlite:///archive.db");
    f.set("DB_TYPE", "postgresql");
    let loaded = Loaded::read(Role::Backup, f.values.clone(), None, true);
    let folder = f.root.path().join("selected");
    let folder = folder.to_str().unwrap();
    for (args, code, capture, database) in [
        (&["stats"][..], 0, 1, 1),
        (&["backup"], 1, 1, 1),
        (&["migrate"], 0, 0, 1),
        (&["--data-dir", folder], 0, 0, 0),
        (&["--help"], 0, 0, 0),
        (&["no-such-command"], 2, 1, 1),
    ] {
        for env in [Environment::from_loaded(&loaded), f.env()] {
            let mut err = vec![];
            let got = block_on(run(
                BIN,
                args.iter().copied(),
                env,
                &mut f.handler,
                &mut vec![],
                &mut err,
            ));
            let stderr = String::from_utf8(err).unwrap();
            assert_eq!(got, code, "{args:?}: {stderr}");
            let count = |warning: &str| stderr.matches(warning).count();
            assert_eq!(
                [
                    count(URL_WARNINGS[0]),
                    count(URL_WARNINGS[1]),
                    count("EVENT_WEBHOOK_ENABLED needs ENABLE_LISTENER"),
                    count("DATABASE_URL overrides the conflicting DB_TYPE"),
                ],
                [capture, capture, capture, database],
                "{args:?}: {stderr}"
            );
        }
    }
}

// As 9.15.1, --data-dir creates its folders before the search for .env.
#[test]
fn a_dotenv_search_can_start_in_a_new_data_dir() {
    let mut f = Fixture::new(&[]);
    let folder = f.root.path().join("new");
    f.dotenv = Some(folder.clone());
    f.expect(BIN, &["--data-dir", folder.to_str().unwrap(), "migrate"], 0);
    assert_eq!(f.handler.calls, ["migrate default"]);
}

/// A stream whose reader went away.
struct Broken;

impl std::io::Write for Broken {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
}

// Default logging, so the settings summary goes to stderr as well.
#[test]
fn a_closed_stderr_stops_no_command() {
    const CONTAINER: (&str, &str) = ("TA_CONTAINER_MIGRATE", "1");
    let run_with_closed_stderr = |extra: &[(&str, &str)], entry: &str, command: &str| {
        let mut f = Fixture::new(&[&BAD_URLS[..], extra].concat());
        f.handler.migrate_warnings = vec!["synthetic migration notice".into()];
        let code = block_on(run(
            entry,
            [command],
            f.env(),
            &mut f.handler,
            &mut vec![],
            &mut Broken,
        ));
        (code, f.handler.calls.join(", "))
    };
    assert_eq!(
        [
            run_with_closed_stderr(&[], BIN, "stats"),
            run_with_closed_stderr(&[], "src", "stats"),
            run_with_closed_stderr(&[CONTAINER], BIN, "stats"),
            run_with_closed_stderr(&[], BIN, "migrate"),
        ],
        [
            "stats",
            "stats",
            "migrate default, stats",
            "migrate default"
        ]
        .map(|calls| (0, calls.to_owned()))
    );
}

#[test]
fn a_closed_stdout_still_ends_the_command() {
    let mut f = Fixture::new(&[]);
    let mut err = vec![];
    let code = block_on(run(
        BIN,
        ["migrate"],
        f.env(),
        &mut f.handler,
        &mut Broken,
        &mut err,
    ));
    assert_eq!(
        (code, String::from_utf8(err).unwrap()),
        (141, String::new())
    );
}

// The binary validates before it runs anything, so it warns whatever fails
// later. A direct run must do the same.
#[test]
fn direct_run_warns_once_before_a_failure_that_precedes_the_settings() {
    let mut f = Fixture::new(&BAD_URLS);
    let file = f.root.path().join("file");
    fs::write(&file, "").unwrap();
    let (_, stderr) = f.expect(BIN, &["--data-dir", file.to_str().unwrap(), "stats"], 1);
    assert_warned_once_before(&stderr, "Cannot create --data-dir");
}

#[test]
fn direct_run_warns_once_before_an_invalid_setting() {
    let mut f = Fixture::new(&[&BAD_URLS[..], &[("TELEGRAM_API_ID", "bad")]].concat());
    let (_, stderr) = f.expect(BIN, &["stats"], 1);
    assert_warned_once_before(&stderr, "TELEGRAM_API_ID must be the numeric API ID");
}

#[test]
fn direct_run_warns_once_before_a_usage_error() {
    let mut f = Fixture::new(&BAD_URLS);
    let (_, stderr) = f.expect(BIN, &["no-such-command"], 2);
    assert_warned_once_before(&stderr, "invalid choice");
}

#[test]
fn uncreatable_data_dir_names_option_and_path() {
    let dir = tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, "not a directory").unwrap();
    let target = blocker.join("nested");
    let mut f = Fixture::new(&[]);
    let (_, err) = f.expect(
        BIN,
        &["--data-dir", target.to_str().unwrap(), "list-chats"],
        1,
    );
    let expected = Path::new("blocker").join("nested");
    assert!(
        err.contains("--data-dir") && err.contains(&expected.display().to_string()),
        "uncreatable --data-dir error dropped option or path: {err}"
    );
}

#[test]
fn legacy_config_preserves_the_self_check_summary() {
    let (_, err) = Fixture::new(LOGIN).expect("telegram_archive.config", &[], 0);
    assert!(err.contains("API ID: 42"));
    assert!(err.contains("Chat types: ['private', 'groups', 'channels']"));
    let mut custom = Fixture::new(&[LOGIN, &[("CHAT_TYPES", "bots,private")]].concat());
    let (_, err) = custom.expect("src.config", &[], 0);
    assert!(err.contains("Chat types: ['bots', 'private']"));
}

#[test]
fn only_a_merge_that_did_not_commit_says_so() {
    for (failure, shown) in [
        (
            "Database error: synthetic",
            "Merge failed: DatabaseError. Nothing was committed to the target database.",
        ),
        (
            "Merge failed: the database did not confirm the commit. Check the target archive before retrying.",
            "Merge failed: the database did not confirm the commit. Check the target archive before retrying.",
        ),
        // The merge is done; only its report could not be written.
        (
            "Merge report failed: I/O error (no storage space)",
            "Merge report failed: I/O error (no storage space)",
        ),
    ] {
        let mut f = Fixture::new(&[]);
        f.handler.merge_fails = Some(failure.into());
        let (_, err) = f.expect(BIN, &["merge", "--source", "other"], 1);
        assert_eq!(err.lines().last(), Some(shown));
    }
}
