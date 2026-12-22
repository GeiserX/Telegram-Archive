// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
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
            return Err(ta_capture::CaptureError::Telegram);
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
