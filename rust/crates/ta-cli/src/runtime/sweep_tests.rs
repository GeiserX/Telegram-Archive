// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::storage::rows;
use std::{fs, sync::Mutex};

type Log = Arc<Mutex<Vec<String>>>;

/// Records "shutdown N" when shut down, and "drop N" when dropped without it.
struct Fake {
    index: usize,
    log: Log,
    shut: bool,
}

impl Drop for Fake {
    fn drop(&mut self) {
        if !self.shut {
            // A panic that drops several clients poisons the log after the first.
            self.log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("drop {}", self.index));
        }
    }
}

/// Account `refuses`, if any, fails to resume, account `held`, if any, finds
/// its session held by another process, and every account in `fails` fails
/// its sweep. Everything else succeeds.
/// With `reports`, each sweep writes a line to the process stderr through the
/// shared helper, as the media sweep and a first-start import do.
#[derive(Default)]
struct Recorder {
    log: Log,
    refuses: Option<usize>,
    held: Option<usize>,
    fails: Vec<usize>,
    unauthorized: bool,
    reports: bool,
}

impl Recorder {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait(?Send)]
impl Sweeps for Recorder {
    type Client = Fake;

    async fn resume(&self, index: usize) -> Result<Fake, Unresumed> {
        if self.refuses == Some(index) {
            return Err(Unresumed::Failed);
        }
        if self.held == Some(index) {
            return Err(Unresumed::Held);
        }
        Ok(Fake {
            index,
            log: self.log.clone(),
            shut: false,
        })
    }

    async fn reset(&self, _: i64) -> Result<u64, ()> {
        Ok(1)
    }

    async fn maintain(&self, _: &mut dyn std::io::Write) -> HandlerResult {
        Ok(())
    }

    async fn sweep(
        &self,
        client: &Fake,
        index: usize,
    ) -> Result<ta_capture::Report, ta_capture::CaptureError> {
        if self.reports {
            ta_say::err!("Account {index}: a media file was skipped.");
        }
        if self.unauthorized {
            return Err(ta_capture::CaptureError::Unauthorized);
        }
        if self.fails.contains(&index) {
            return Err(ta_capture::CaptureError::Telegram("synthetic".into()));
        }
        Ok(ta_capture::Report {
            account_id: i32::try_from(client.index).unwrap(),
            ..Default::default()
        })
    }

    async fn after_backup(&self, _: i64) -> JobResult {
        Ok(())
    }

    async fn shutdown(&self, mut client: Fake) -> JobResult {
        client.shut = true;
        self.log
            .lock()
            .unwrap()
            .push(format!("shutdown {}", client.index));
        Ok(())
    }
}

/// A closed pipe: every write fails.
struct Closed;

impl std::io::Write for Closed {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
}

#[tokio::test]
async fn a_refusal_with_a_closed_stderr_shuts_down_every_held_client() {
    let sweeps = Recorder {
        held: Some(3),
        ..Default::default()
    };
    let result = sweep_with(&sweeps, &[1, 2, 3], Some(5), &mut Vec::new(), &mut Closed).await;
    assert!(result.is_err());
    assert_eq!(sweeps.log(), ["shutdown 1", "shutdown 2"]);
}

/// As 9.14.2's run_backup (telegram_backup.py:6349-6359): one account's
/// failure re-raises, and with several accounts the run fails only when every
/// account failed. Each failed account is still reported by its index.
#[tokio::test]
async fn a_backup_fails_only_when_every_account_failed() {
    for (indexes, refuses, fails, ok) in [
        (&[1, 2][..], None, vec![], true),
        (&[1, 2], None, vec![2], true),
        (&[1, 2], Some(1), vec![], true),
        (&[1, 2], Some(1), vec![2], false),
        (&[1, 2], None, vec![1, 2], false),
        (&[1], None, vec![1], false),
        (&[1], Some(1), vec![], false),
    ] {
        let sweeps = Recorder {
            refuses,
            fails: fails.clone(),
            ..Default::default()
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = sweep_with(&sweeps, indexes, None, &mut out, &mut err).await;
        let err = String::from_utf8(err).unwrap();
        assert_eq!(
            result.is_ok(),
            ok,
            "{indexes:?} {refuses:?} {fails:?}: {err}"
        );
        for i in fails.iter().chain(&refuses) {
            assert!(err.contains(&format!("Account {i}: ")), "{err}");
        }
        assert_eq!(
            sweeps.log().len(),
            indexes.len() - usize::from(refuses.is_some())
        );
    }
}

/// As 9.14.2's run_backup, which backfill-topics runs: an account that cannot
/// resume is reported and the others still run; the run fails only when every
/// account failed.
#[tokio::test]
async fn a_topic_backfill_continues_past_an_account_that_cannot_resume() {
    let sweeps = Recorder {
        refuses: Some(1),
        ..Default::default()
    };
    let mut err = Vec::new();
    let result = sweep_with(&sweeps, &[1, 2, 3], Some(5), &mut Vec::new(), &mut err).await;
    let err = String::from_utf8(err).unwrap();
    assert!(result.is_ok(), "{err}");
    assert_eq!(sweeps.log(), ["shutdown 2", "shutdown 3"]);
    assert_eq!(err.matches("Account 1: ").count(), 1, "{err}");
    let sweeps = Recorder {
        refuses: Some(1),
        ..Default::default()
    };
    let result = sweep_with(&sweeps, &[1], Some(5), &mut Vec::new(), &mut Vec::new()).await;
    assert!(result.is_err());
    // Another process on a session still stops the whole run.
    let sweeps = Recorder {
        held: Some(2),
        ..Default::default()
    };
    let result = sweep_with(
        &sweeps,
        &[1, 2, 3],
        Some(5),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(sweeps.log(), ["shutdown 1"]);
}

/// A diagnostic nobody reads must not end the run: the next account still
/// runs, and the run fails only when every account failed.
#[tokio::test]
async fn a_closed_stderr_does_not_skip_the_next_account() {
    let sweeps = Recorder {
        refuses: Some(1),
        fails: vec![2],
        ..Default::default()
    };
    let result = sweep_with(&sweeps, &[1, 2, 3], None, &mut Vec::new(), &mut Closed).await;
    assert!(result.is_ok());
    assert_eq!(sweeps.log(), ["shutdown 2", "shutdown 3"]);
}

#[tokio::test]
async fn a_closed_stdout_after_the_first_sweep_shuts_down_every_held_client() {
    let sweeps = Recorder::default();
    let result = sweep_with(&sweeps, &[1, 2, 3], Some(5), &mut Closed, &mut Vec::new()).await;
    assert!(result.is_err());
    assert_eq!(sweeps.log(), ["shutdown 1", "shutdown 2", "shutdown 3"]);
}

#[cfg(unix)]
const CHILD: &str = "TA_SWEEP_CLOSED_STDERR_CHILD";
#[cfg(unix)]
const NAME: &str =
    "runtime::sweep_tests::a_sweep_that_reports_to_a_closed_stderr_shuts_down_every_held_client";

/// Each account's sweep reports a line to a stderr nobody reads. Every held
/// client must still be shut down, not dropped.
#[cfg(unix)]
#[test]
fn a_sweep_that_reports_to_a_closed_stderr_shuts_down_every_held_client() {
    use std::process::{Command, Stdio};
    if std::env::var_os(CHILD).is_some() {
        let sweeps = Recorder {
            reports: true,
            ..Default::default()
        };
        let run = std::panic::AssertUnwindSafe(|| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(sweep_with(
                    &sweeps,
                    &[1, 2, 3],
                    Some(5),
                    &mut Vec::new(),
                    &mut std::io::sink(),
                ))
        });
        let _ = std::panic::catch_unwind(run);
        let log = sweeps
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        ta_say::out!("log {log:?}").unwrap();
        return;
    }
    let child = |stderr: Stdio| {
        Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .stderr(stderr)
            .output()
            .unwrap()
    };
    let shut = r#"log ["shutdown 1", "shutdown 2", "shutdown 3"]"#;
    // Control: with stderr open, the reports are there.
    let open = child(Stdio::piped());
    assert!(
        String::from_utf8_lossy(&open.stderr).contains("Account 3: a media file was skipped."),
        "{open:?}"
    );
    assert!(
        String::from_utf8_lossy(&open.stdout).contains(shut),
        "{open:?}"
    );
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let closed = child(writer.into());
    assert!(
        String::from_utf8_lossy(&closed.stdout).contains(shut),
        "{closed:?}"
    );
}

/// With no account to hold, a chat the archive lacks stops the run at the
/// cursor reset, before the media pass can move a file or a stored path.
#[tokio::test]
async fn a_missing_chat_changes_no_media_and_no_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let env = Environment::from_map([("BACKUP_PATH", dir.path().to_str().unwrap())]);
    let mut config = Config::from_map(env.values()).unwrap();
    config.accounts.clear();
    let root = config.media_path.clone();
    let paths = async |db: &Database| -> Vec<(String, i64)> {
        rows!(
            db,
            fetch_all,
            "SELECT m.file_path, c.last_synced_message_id FROM media m JOIN chats c ON c.id=m.chat_id"
        )
        .unwrap()
    };
    let before = with_db(&env, async |db| {
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES (8,'first','private',12);
            INSERT INTO media(account_id,id,chat_id,file_path,file_name,downloaded)
            VALUES (1,'x',8,'8/sample.jpg.22.1234','sample.jpg',1);",
        )
        .execute(pool)
        .await
        .unwrap();
        Ok(paths(db).await)
    })
    .await
    .unwrap();
    assert_eq!(before, [("8/sample.jpg.22.1234".to_owned(), 12)]);
    // The shared-media migration would shard the first and the extension
    // repair would rename the second.
    fs::create_dir_all(root.join("_shared")).unwrap();
    fs::create_dir_all(root.join("8")).unwrap();
    fs::write(root.join("_shared/flat"), b"shared").unwrap();
    fs::write(root.join("8/sample.jpg.22.1234"), b"photo").unwrap();
    let tree = || {
        let mut files: Vec<_> = walk(&root);
        files.sort();
        files
    };
    let files = tree();
    assert_eq!(files, ["8/sample.jpg.22.1234", "_shared/flat"]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let ran = backfill_topics(
        Context {
            config: &config,
            env: &env,
            out: &mut out,
            err: &mut err,
        },
        99,
    )
    .await;
    assert_eq!(ran, Ok(false));
    assert_eq!(tree(), files);
    let after = with_db(&env, async |db| Ok(paths(db).await)).await.unwrap();
    assert_eq!(after, before);
}

fn walk(root: &std::path::Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let relative = path.strip_prefix(root).unwrap();
                files.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    files
}

#[tokio::test]
async fn replay_reports_zero_new_messages_in_the_summary() {
    let mut out = Vec::new();
    let result = sweep_with(&Recorder::default(), &[1], None, &mut out, &mut Vec::new()).await;
    assert!(result.is_ok());
    let summary = String::from_utf8(out).unwrap();
    assert!(summary.contains("0 new messages"), "{summary}");
}

#[tokio::test]
async fn rejected_one_shot_backup_explains_how_to_replace_the_login() {
    let sweeps = Recorder {
        unauthorized: true,
        ..Default::default()
    };
    let mut err = Vec::new();
    assert!(
        sweep_with(&sweeps, &[1], None, &mut Vec::new(), &mut err)
            .await
            .is_err()
    );
    let err = String::from_utf8(err).unwrap();
    assert!(
        err.contains(&signed_out(1)),
        "rejected sweep omitted login steps: {err}"
    );
    assert_eq!(sweeps.log(), ["shutdown 1"]);
}

/// Reaches the transfer of the only file, writes a part of it and waits.
#[cfg(unix)]
struct Stalled;

#[cfg(unix)]
impl ta_backup::Client for Stalled {
    async fn dialogs(&mut self, archived: bool) -> ta_backup::Result<Vec<ta_backup::User>> {
        let user = ta_backup::User {
            id: 44,
            first_name: "Synthetic".into(),
        };
        Ok(if archived { vec![] } else { vec![user] })
    }
    async fn history(&mut self, _: i64, _: i64) -> ta_backup::Result<()> {
        Ok(())
    }
    async fn next_message(&mut self) -> ta_backup::Result<Option<ta_backup::Message>> {
        Ok(Some(ta_backup::Message {
            id: 1,
            date: self.history_observed_at(),
            sender: self.dialogs(false).await?.remove(0),
            text: "synthetic".into(),
            reply_to: None,
            edit_date: None,
            document: Some(ta_backup::Document {
                id: 7,
                name: "file.bin".into(),
                size: 100,
                mime_type: "application/octet-stream".into(),
            }),
            reactions: None,
        }))
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        "2024-02-03T04:05:06".parse().unwrap()
    }
    async fn download(
        &mut self,
        _: i64,
        _: i64,
        _: &ta_backup::Document,
    ) -> ta_backup::Result<Vec<u8>> {
        unreachable!("the sweep uses download_to")
    }
    async fn download_to(
        &mut self,
        _: i64,
        _: i64,
        _: &ta_backup::Document,
        path: &std::path::Path,
    ) -> ta_backup::Result<()> {
        fs::write(path, b"part")?;
        ta_say::out!("downloading").unwrap();
        std::future::pending().await
    }
    async fn pinned(&mut self, _: i64, _: usize) -> ta_backup::Result<Vec<i64>> {
        Ok(vec![])
    }
    async fn folders(&mut self) -> ta_backup::Result<Vec<ta_backup::Folder>> {
        Ok(vec![])
    }
}

#[cfg(unix)]
struct Downloading<'a> {
    db: &'a Database,
    root: &'a std::path::Path,
    clients: Recorder,
}

#[cfg(unix)]
#[async_trait(?Send)]
impl Sweeps for Downloading<'_> {
    type Client = Fake;
    async fn resume(&self, index: usize) -> Result<Fake, Unresumed> {
        self.clients.resume(index).await
    }
    async fn reset(&self, _: i64) -> Result<u64, ()> {
        Ok(1)
    }
    async fn maintain(&self, _: &mut dyn std::io::Write) -> HandlerResult {
        Ok(())
    }
    async fn sweep(
        &self,
        _: &Fake,
        _: usize,
    ) -> Result<ta_capture::Report, ta_capture::CaptureError> {
        let archive =
            ta_backup::Archive::open(self.db.clone(), self.root.into(), 33, 1, "Synthetic").await?;
        let now = ta_backup::Client::history_observed_at(&Stalled);
        archive
            .sweep(&mut Stalled, now, std::num::NonZeroUsize::MIN)
            .await?;
        unreachable!("the download never ends")
    }
    async fn after_backup(&self, _: i64) -> JobResult {
        Ok(())
    }
    async fn shutdown(&self, client: Fake) -> JobResult {
        // Ready at once, so only the wait before the close can clear the flag.
        ta_say::out!("shutdown {}", client.index).unwrap();
        self.clients.shutdown(client).await
    }
}

#[cfg(unix)]
const INTERRUPTED: &str = "TA_SWEEP_INTERRUPTED_CHILD";

/// Run the child of the test below on `root` and send it Ctrl+C during its
/// transfer, after `first`. Returns its exit code and the rest of its output.
#[cfg(unix)]
fn interrupt_download(root: &std::path::Path, first: impl FnOnce()) -> (Option<i32>, String) {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let name = "ctrl_c_during_a_download_leaves_an_archive_that_is_not_busy";
    let log = tempfile::NamedTempFile::new().unwrap();
    let before = parts(root);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([&format!("runtime::sweep_tests::{name}"), "--exact"])
        .args(["--nocapture", "--test-threads=1"])
        .env(INTERRUPTED, root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log.reopen().unwrap())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let said = BufReader::new(child.stdout.take().unwrap());
    let pid = child.id().to_string();
    std::thread::spawn(move || said.lines().try_for_each(|line| tx.send(line.unwrap())));
    let mut next = || {
        let line = rx.recv_timeout(std::time::Duration::from_secs(60));
        if line == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            child.kill().unwrap();
            panic!("the child does not go on");
        }
        line.ok()
    };
    while !next().expect("it ended early").ends_with("downloading") {}
    // The transfer is active: the flag is set and the part exists.
    assert!(parts(root) > before);
    first();
    let sent = Command::new("kill").args(["-INT", &pid]).status().unwrap();
    assert!(sent.success());
    // The output ends with the child.
    let mut rest: String = std::iter::from_fn(next).collect();
    rest += &fs::read_to_string(&log).unwrap();
    (child.wait().unwrap().code(), rest)
}

/// How many files the archive holds beside its database.
#[cfg(unix)]
fn parts(root: &std::path::Path) -> usize {
    let files = walk(root);
    files.iter().filter(|f| !f.contains(".db")).count()
}

/// Ctrl+C during a transfer: as 9.x does in `finally`, the backup clears its
/// busy flag, disconnects and closes the database before the process ends.
#[cfg(unix)]
#[test]
fn ctrl_c_during_a_download_leaves_an_archive_that_is_not_busy() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let settings = |root: &std::path::Path| {
        // Longer than the stop waits for the reset.
        let timeout = ("DATABASE_TIMEOUT", "5");
        let env = Environment::from_map([("BACKUP_PATH", root.to_str().unwrap()), timeout]);
        let config = Config::from_map(env.values()).unwrap();
        (env, config)
    };
    if let Some(root) = std::env::var_os(INTERRUPTED) {
        let (env, config) = settings(root.as_ref());
        // What `main` does, without Telegram.
        let runtime = runtime();
        runtime.block_on(async {
            tokio::select! {
                biased;
                () = crate::interrupted() => {}
                _ = with_sweep(&env, async |db| {
                    let sweeps = Downloading {
                        db,
                        root: &config.media_path,
                        clients: Recorder::default(),
                    };
                    let (mut out, mut err) = (Vec::new(), Vec::new());
                    sweep_with(&sweeps, &[1], None, &mut out, &mut err).await
                }) => panic!("the sweep ended"),
            }
        });
        runtime.shutdown_timeout(std::time::Duration::from_secs(5));
        std::process::exit(130);
    }
    let dir = tempfile::tempdir().unwrap();
    let (env, config) = settings(dir.path());
    let query = |sql: &'static str| {
        runtime().block_on(with_db(&env, async |db| {
            db.migrate().await.unwrap();
            let Database::Sqlite(pool) = db else {
                unreachable!()
            };
            sqlx::query(sql).execute(pool).await.unwrap();
            let flag: (String,) =
                sqlx::query_as("SELECT value FROM metadata WHERE key='backup_in_progress'")
                    .fetch_one(pool)
                    .await
                    .unwrap();
            Ok(flag.0)
        }))
    };
    const SET: &str = "INSERT INTO metadata(key,value) VALUES('backup_in_progress','1')
         ON CONFLICT(key) DO UPDATE SET value='1'";
    assert_eq!(query(SET).unwrap(), "1");
    let source = tempfile::tempdir().unwrap();
    let (other, _) = settings(source.path());
    runtime()
        .block_on(with_db(&other, async |db| {
            db.migrate().await.unwrap();
            let root = source.path().into();
            let made = ta_backup::Archive::open(db.clone(), root, 55, 1, "Other").await;
            made.map(drop).map_err(|_| Failure::Reported)
        }))
        .unwrap();
    let archive = |root: &std::path::Path| {
        walk(root)
            .into_iter()
            .find(|name| name.ends_with(".db"))
            .map(|name| root.join(name))
            .unwrap()
    };
    let merge = || {
        let args = ta_command::Merge {
            source: archive(source.path()).to_str().unwrap().into(),
            source_media: None,
            account: None,
            add_missing_parents: false,
            dry_run: true,
        };
        let ctx = Context {
            config: &config,
            env: &env,
            out: &mut Vec::new(),
            err: &mut Vec::new(),
        };
        runtime().block_on(ta_command::Handlers::merge(&mut crate::Commands, ctx, args))
    };
    // Control: a busy archive is refused.
    let refused = format!("{:?}", merge().unwrap_err());
    assert!(refused.contains("a backup is running"), "{refused}");

    // A reset that fails is reported, and the flag stays.
    const STUCK: &str = "CREATE TRIGGER stuck BEFORE UPDATE ON metadata
         WHEN NEW.key='backup_in_progress' AND NEW.value='0'
         BEGIN SELECT RAISE(ABORT,'stuck'); END";
    query(STUCK).unwrap();
    let failed = "Failed to clear backup_in_progress flag: ";
    let (code, said) = interrupt_download(dir.path(), || ());
    assert_eq!(code, Some(130));
    assert!(said.contains(failed), "{said}");
    assert_eq!(query("DROP TRIGGER stuck").unwrap(), "1");
    // So is one that another program holds up.
    let (other, url) = (
        runtime(),
        format!("sqlite://{}", archive(dir.path()).display()),
    );
    use sqlx::Connection;
    let mut lock = None;
    let (code, said) = interrupt_download(dir.path(), || {
        lock = Some(other.block_on(async {
            let mut lock = sqlx::SqliteConnection::connect(&url).await.unwrap();
            let begin = sqlx::query("BEGIN IMMEDIATE");
            begin.execute(&mut lock).await.unwrap();
            lock
        }));
    });
    assert_eq!(code, Some(130));
    assert!(said.contains("did not answer in time"), "{said}");
    other.block_on(lock.unwrap().close()).unwrap();
    assert_eq!(query("SELECT 1").unwrap(), "1");

    let (code, rest) = interrupt_download(dir.path(), || ());
    assert_eq!(code, Some(130));
    assert!(!rest.contains(failed), "{rest}");
    assert!(rest.contains("shutdown 1"), "{rest}");
    // Closing the last connection removes the SQLite log.
    let mut log = archive(dir.path()).into_os_string();
    log.push("-wal");
    assert!(!std::path::Path::new(&log).exists());
    assert_eq!(parts(&config.media_path), 0);
    assert_eq!(query("SELECT 1").unwrap(), "0");
    let mut out = Vec::new();
    let ctx = Context {
        config: &config,
        env: &env,
        out: &mut out,
        err: &mut Vec::new(),
    };
    runtime()
        .block_on(ta_command::Handlers::stats(&mut crate::Commands, ctx))
        .unwrap();
    assert!(!out.is_empty());
    assert_eq!(merge(), Ok(()));
}

#[test]
fn a_failed_login_names_its_setting_and_the_folder_it_kept() {
    let one = Environment::from_map([("TELEGRAM_PHONE", "00001")]);
    let many = Environment::from_map([("TG_ACCOUNT_2_PHONE_NUMBER", "00001")]);
    assert_eq!(phone_setting(&one, 1), "TELEGRAM_PHONE");
    assert_eq!(phone_setting(&many, 2), "TG_ACCOUNT_2_PHONE_NUMBER");
    let text = |error, kept| login_failure(2, &error, &"/s/name", &phone_setting(&many, 2), kept);
    let wrong = text(Error::WrongAccount, true);
    assert!(
        wrong.contains("Check TG_ACCOUNT_2_PHONE_NUMBER.") && !wrong.contains("TELEGRAM_PHONE"),
        "{wrong}"
    );
    for error in [
        || Error::Disconnected,
        || Error::Stopped,
        || Error::Attempts,
        || Error::Cancelled,
    ] {
        let kept = text(error(), true);
        assert!(kept.contains("/s/name was kept"), "{kept}");
        let gone = text(error(), false);
        assert!(!gone.contains("/s/name"), "{gone}");
    }
}
