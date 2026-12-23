// SPDX-License-Identifier: GPL-3.0-or-later
//! The archive owns the database pool. A timer owns its HTTP clients across
//! ticks, while each backup can drain independently even with the timer off.
use std::sync::Arc;
use ta_command::Environment;
use ta_config::{Config, Transcription};
use ta_db::Database;
use ta_jobs::{
    Runner,
    transcription::{ConfigError, DrainSettings, ProviderOptions, TranscriptionClient},
};
use ta_notify::realtime::{RealtimeConfig, RealtimeNotifier};
use ta_schedule::runtime::{DrainStats, JobError, JobResult};

fn provider(t: &Transcription) -> JobResult<TranscriptionClient> {
    let options = ProviderOptions {
        provider: serde_json::from_value(t.provider.clone().into()).map_err(|_| JobError)?,
        preset: serde_json::from_value(t.preset.clone().into()).map_err(|_| JobError)?,
        model: t.model.clone(),
        language: t.language.clone(),
        diarize: t.diarize,
        hotwords: t.hotwords.clone(),
        callback_url: (!t.callback_url.is_empty()).then(|| t.callback_url.clone()),
    };
    TranscriptionClient::new(&t.url, &t.api_key, options).map_err(|error| {
        if error == ConfigError::Certificates {
            ta_say::say!(Warn, "transcription", "{error}");
        }
        JobError
    })
}

fn settings(t: &Transcription) -> DrainSettings {
    DrainSettings {
        enabled: t.enabled && !t.url.is_empty(),
        types: t.types.iter().cloned().collect(),
        priority_chat_ids: t.priority_chat_ids.clone(),
        per_run: usize::try_from(t.backfill_per_run).unwrap_or(usize::MAX),
        // The worker accepts unsigned durations. Never turn a negative
        // configured limit into permission to send arbitrarily long files.
        max_seconds: Some(t.max_seconds.max(0) as u64),
        max_upload_mb: t.max_upload_mb_set.then_some(t.max_upload_mb as u64),
    }
}

fn notifier(db: &Database, cfg: &Config, env: &Environment) -> JobResult<RealtimeNotifier> {
    if let Database::Postgres(pool) = db {
        return Ok(RealtimeNotifier::postgres(pool.clone()));
    }
    RealtimeNotifier::new(viewer(cfg, env)?).map_err(|_| JobError)
}

pub(super) fn viewer(cfg: &Config, env: &Environment) -> JobResult<RealtimeConfig> {
    // Mirror the viewer's SQLite secret location, including --data-dir and
    // dotenv overrides from this invocation, without rereading process state.
    let config = RealtimeConfig {
        database_url: match env.get("DATABASE_URL").filter(|url| !url.is_empty()) {
            Some(url) => url.to_owned(),
            // The viewer keys its push secret on this exact form.
            None => format!("sqlite:///{}", cfg.database_path.display()),
        },
        viewer_host: env.get("VIEWER_HOST").unwrap_or("localhost").into(),
        viewer_port: env
            .get("VIEWER_PORT")
            .unwrap_or("8080")
            .parse()
            .map_err(|_| JobError)?,
        push_secret: env.get("INTERNAL_PUSH_SECRET").map(str::to_owned),
        ..RealtimeConfig::default()
    };
    Ok(config)
}

pub(super) struct Drain {
    runner: Runner,
    client: TranscriptionClient,
    settings: DrainSettings,
}

impl Drain {
    pub(super) fn open(db: &Database, cfg: &Config, env: &Environment) -> JobResult<Self> {
        let client = provider(&cfg.transcription)?;
        let runner = Runner::new(db.clone(), &cfg.media_path);
        let runner = match notifier(db, cfg, env) {
            Ok(sender) => runner.with_notifier(Arc::new(sender)),
            Err(_) => {
                ta_say::say!(
                    Warn,
                    "realtime",
                    "Transcript notifications unavailable. Check viewer push settings."
                );
                runner
            }
        };
        Ok(Self {
            runner,
            client,
            settings: settings(&cfg.transcription),
        })
    }

    pub(super) async fn tick(&mut self, account_id: i64) -> JobResult<DrainStats> {
        let stats = self
            .runner
            .tick(account_id, &mut self.client, &self.settings)
            .await
            .map_err(|_| JobError)?
            .unwrap_or_default();
        Ok(DrainStats {
            done: stats.done as u64,
            submitted: stats.submitted as u64,
            stalled: stats.stalled as u64,
            unreachable: stats.unreachable as u64,
            refused: stats.refused as u64,
            failed: stats.failed as u64,
            file_refusals: stats.file_refusals as u64,
        })
    }
}

/// Use the persisted account ID, including for an archive with no new downloads.
/// Only the post-sweep drain may hand missing media back for download.
pub(super) async fn after_backup(
    db: &Database,
    cfg: &Config,
    env: &Environment,
    account_id: i64,
) -> JobResult {
    if !cfg.transcription.enabled || cfg.transcription.url.is_empty() {
        return Ok(());
    }
    let mut drain = Drain::open(db, cfg, env)?;
    let stats = drain
        .runner
        .drain(account_id, &mut drain.client, &drain.settings)
        .await
        .map_err(|_| JobError)?;
    if stats.refused > 0 || stats.unreachable > 0 || stats.stalled > 0 {
        return Err(JobError);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Jobs;
    use serde_json::{Value, json};
    use std::{fs, time::Duration};
    use ta_config::v10::{Loaded, Role};
    use ta_jobs::transcription::{Preset, Provider};
    use ta_schedule::runtime::{Account, BackupJobs, DrainOutcome};
    use tokio::sync::{Mutex, Notify};
    use wiremock::{
        Mock, MockServer, Request, ResponseTemplate,
        matchers::{header, method, path},
    };

    /// The viewer names its SQLite file without escaping it, and the secret
    /// resolver does not decode the URL. `%`, `?` and `#` in BACKUP_PATH must
    /// still lead both sides to the same `.push-secret`.
    #[cfg(unix)]
    #[test]
    fn push_secret_dir_matches_the_viewer_for_an_unusual_backup_path() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("archive%fixture");
        fs::create_dir(&backup).unwrap();
        let env = Environment::from_map([("BACKUP_PATH", backup.to_str().unwrap())]);
        let cfg = Config::from_map(env.values()).unwrap();
        let ours = viewer(&cfg, &env).unwrap().database_url;
        let theirs = format!("sqlite:///{}", cfg.database_path.display());
        let token = ta_notify::realtime::resolve_internal_push_secret(&ours, None);
        assert!(token.is_some());
        assert_eq!(
            token,
            ta_notify::realtime::resolve_internal_push_secret(&theirs, None)
        );
    }

    // The worker deliberately skips ticks during any other process-local drain.
    static SERIAL: Mutex<()> = Mutex::const_new(());
    const ACCOUNT: Account = Account { index: 1, id: 7 };

    struct Fixture {
        _dir: tempfile::TempDir,
        db: Database,
        env: Environment,
        cfg: Config,
        server: MockServer,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            let set = [
                ("BACKUP_PATH", dir.path().to_str().unwrap().to_owned()),
                ("DOWNLOAD_MEDIA", "false".into()),
                ("TRANSCRIPTION_URL", server.uri()),
                ("TRANSCRIPTION_API_KEY", "synthetic-provider".into()),
                ("TRANSCRIPTION_PROVIDER", "openai".into()),
                ("VIEWER_HOST", "127.0.0.1".into()),
                ("VIEWER_PORT", format!(" {} ", server.address().port())),
                ("INTERNAL_PUSH_SECRET", "synthetic-push".into()),
            ];
            // As the program starts: 9.x sends to a port with blanks too.
            let set = set.map(|(name, value)| (name.to_owned(), value)).into();
            let loaded = Loaded::read(Role::Backup, set, None, true);
            let env = Environment::from_map(loaded.effective());
            let cfg = Config::from_map(env.values()).unwrap();
            let db = Database::connect(&ta_db::sqlite_url(&cfg.database_path).unwrap())
                .await
                .unwrap();
            db.migrate().await.unwrap();
            Self {
                _dir: dir,
                db,
                env,
                cfg,
                server,
            }
        }

        fn pool(&self) -> &sqlx::SqlitePool {
            let Database::Sqlite(pool) = &self.db else {
                unreachable!()
            };
            pool
        }

        async fn seed(&self) {
            fs::create_dir_all(&self.cfg.media_path).unwrap();
            fs::write(
                self.cfg.media_path.join("sample.ogg"),
                b"OggS synthetic voice",
            )
            .unwrap();
            sqlx::raw_sql(
                "INSERT INTO accounts(id) VALUES (7);
                 INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                     VALUES (7,11,'test','private',1);
                 INSERT INTO messages(account_id,id,chat_id,date,is_outgoing,is_pinned)
                     VALUES (7,1,11,CURRENT_TIMESTAMP,0,0);
                 INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,downloaded,duration,download_attempts,download_date)
                     VALUES (7,11,1,'sample','voice','sample.ogg',1,3,0,CURRENT_TIMESTAMP);"
            ).execute(self.pool()).await.unwrap();
        }

        fn scheduler(&self) -> Jobs<'_> {
            Jobs {
                db: &self.db,
                report: super::super::report::Report::new(&self.cfg),
                cfg: Arc::new(self.cfg.clone()),
                path: "",
                env: &self.env,
                drain: Mutex::new(None),
                slots: vec![],
                starting: vec![],
                retiring: vec![],
            }
        }
    }

    #[test]
    fn python_settings_keep_provider_defaults_and_explicit_limits() {
        let cfg = Config::from_map([
            ("TRANSCRIPTION_URL", "http://127.0.0.1:1"),
            ("TRANSCRIPTION_PROVIDER", "OpenAI"),
            ("TRANSCRIPTION_PRESET", "Fast"),
            ("TRANSCRIPTION_LANGUAGE", "es"),
            ("TRANSCRIPTION_MODEL", "demo-model"),
            ("TRANSCRIPTION_HOTWORDS", "one, two, one"),
            ("TRANSCRIPTION_DIARIZE", "on"),
            ("TRANSCRIPTION_CALLBACK_URL", "http://127.0.0.1:1/callback"),
            ("TRANSCRIPTION_TYPES", "voice, audio"),
            ("TRANSCRIPTION_MAX_SECONDS", "0"),
            ("TRANSCRIPTION_PRIORITY_CHAT_IDS", "9, 2, 9"),
            ("TRANSCRIPTION_BACKFILL_PER_RUN", "3"),
        ])
        .unwrap();
        let t = &cfg.transcription;
        let client = provider(t).unwrap();
        let o = client.options();
        assert_eq!(o.provider, Provider::OpenAi);
        assert_eq!(o.preset, Preset::Fast);
        assert_eq!(o.model, "demo-model");
        assert_eq!(o.language, "es");
        assert_eq!(o.prompt(), "one, two, one");
        assert!(o.diarize);
        assert_eq!(
            o.callback_url.as_deref(),
            Some("http://127.0.0.1:1/callback")
        );
        let s = settings(t);
        assert_eq!(s.types, ["audio", "voice"]);
        assert_eq!(s.priority_chat_ids, [9, 2]);
        assert_eq!(s.per_run, 3);
        assert_eq!(s.max_seconds, Some(0));
        assert_eq!(s.upload_limit(o.provider), Some(25 * 1024 * 1024));
        let explicit = Config::from_map([("TRANSCRIPTION_MAX_UPLOAD_MB", "0")]).unwrap();
        assert_eq!(
            settings(&explicit.transcription).upload_limit(o.provider),
            None
        );
    }

    #[tokio::test]
    async fn backup_drains_existing_media_with_timer_off_and_notifies_without_text() {
        let _guard = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        f.cfg.transcription.drain_interval_minutes = 0;
        f.seed().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer synthetic-provider"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"text":"synthetic answer"})),
            )
            .expect(1)
            .mount(&f.server)
            .await;
        Mock::given(method("POST"))
            .and(path("/internal/push"))
            .and(header("authorization", "Bearer synthetic-push"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&f.server)
            .await;
        after_backup(&f.db, &f.cfg, &f.env, ACCOUNT.id)
            .await
            .unwrap();
        let (id, text): (i64, String) = sqlx::query_as(
            "SELECT id,text FROM media_transcripts WHERE account_id=7 AND status='done'",
        )
        .fetch_one(f.pool())
        .await
        .unwrap();
        assert_eq!(text, "synthetic answer");
        let requests = f.server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(String::from_utf8_lossy(&requests[0].body).contains("OggS synthetic voice"));
        let event: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(
            event,
            json!({
                "type":"transcript", "chat_id":11, "account_id":7,
                "data":{"account_id":7,"chat_id":11,"message_id":1,"media_id":"sample","transcript_id":id,"status":"done"}
            })
        );
    }

    #[tokio::test]
    async fn a_failed_reload_of_the_tracked_chats_does_not_fail_the_backup() {
        let f = Fixture::new().await;
        let jobs = f.scheduler();
        f.db.close().await;
        assert!(jobs.reload_tracked_chats(ACCOUNT).await.is_ok());
        // The first read of a listener still needs its chats.
        assert!(jobs.scope(ACCOUNT).await.is_err());
    }

    #[tokio::test]
    async fn disabled_and_idle_drains_never_contact_the_provider() {
        let _guard = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        f.cfg.transcription.provider = "auto".into();
        f.cfg.transcription.enabled = false;
        after_backup(&f.db, &f.cfg, &f.env, ACCOUNT.id)
            .await
            .unwrap();
        f.cfg.transcription.enabled = true;
        let jobs = f.scheduler();
        jobs.open_drain().await.unwrap();
        assert_eq!(
            jobs.drain_if_waiting(ACCOUNT).await.unwrap().outcome(),
            DrainOutcome::Idle
        );
        jobs.close_drain().await.unwrap();
        jobs.close_drain().await.unwrap();
        f.cfg.transcription.url.clear();
        after_backup(&f.db, &f.cfg, &f.env, ACCOUNT.id)
            .await
            .unwrap();
        assert!(f.server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn timer_submits_jobs_only_for_the_resolved_archive_account() {
        let _guard = SERIAL.lock().await;
        let mut f = Fixture::new().await;
        f.cfg.transcription.provider = "akou".into();
        f.cfg.transcription.callback_url = format!("{}/callback", f.server.uri());
        f.seed().await;
        for (verb, route, response) in [
            (
                "GET",
                "/v1/server",
                json!({"name":"akou","capabilities":{"jobs":true}}),
            ),
            ("GET", "/v1/events", json!({"events":[]})),
            (
                "POST",
                "/v1/jobs",
                json!({"id":"test-job","status":"queued"}),
            ),
        ] {
            Mock::given(method(verb))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(1)
                .mount(&f.server)
                .await;
        }
        let jobs = f.scheduler();
        jobs.open_drain().await.unwrap();
        let other = Account { index: 1, id: 1 };
        assert_eq!(
            jobs.drain_if_waiting(other).await.unwrap().outcome(),
            DrainOutcome::Idle
        );
        assert!(f.server.received_requests().await.unwrap().is_empty());
        let tick = jobs.drain_if_waiting(ACCOUNT).await.unwrap();
        assert_eq!(tick.submitted, 1);
        assert_eq!(tick.outcome(), DrainOutcome::Progress);
        let requests = f.server.received_requests().await.unwrap();
        // A queued job must not trigger a terminal notification.
        assert_eq!(requests.len(), 3);
        assert!(
            String::from_utf8_lossy(&requests[2].body).contains(&f.cfg.transcription.callback_url)
        );
        let job: String = sqlx::query_scalar(
            "SELECT job_id FROM media_transcripts WHERE account_id=7 AND status='queued'",
        )
        .fetch_one(f.pool())
        .await
        .unwrap();
        assert_eq!(job, "test-job");
        jobs.close_drain().await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_upload_releases_drain_and_resumes_the_same_stale_row() {
        let _guard = SERIAL.lock().await;
        let f = Fixture::new().await;
        f.seed().await;
        let jobs = f.scheduler();
        jobs.open_drain().await.unwrap();
        let uploaded = Arc::new(Notify::new());
        let signal = uploaded.clone();
        Mock::given(path("/v1/audio/transcriptions"))
            .respond_with(move |_: &Request| {
                signal.notify_one();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
            })
            .up_to_n_times(1)
            .expect(1)
            .mount(&f.server)
            .await;
        // Drop the pending tick just as run_forever does on shutdown.
        tokio::select! {
            result = jobs.drain_if_waiting(ACCOUNT) => panic!("unexpected completion: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(10), uploaded.notified()) => result.unwrap(),
        }
        jobs.close_drain().await.unwrap();
        let id: i64 = sqlx::query_scalar(
            "SELECT id FROM media_transcripts WHERE account_id=7 AND status='queued' AND job_id IS NULL"
        ).fetch_one(f.pool()).await.unwrap();
        jobs.open_drain().await.unwrap();
        assert_eq!(
            jobs.drain_if_waiting(ACCOUNT).await.unwrap().outcome(),
            DrainOutcome::Idle
        );
        assert_eq!(f.server.received_requests().await.unwrap().len(), 1);
        sqlx::query(
            "UPDATE media_transcripts SET requested_at=datetime('now','-11 minutes') WHERE id=$1",
        )
        .bind(id)
        .execute(f.pool())
        .await
        .unwrap();
        Mock::given(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(403))
            .up_to_n_times(1)
            .expect(1)
            .mount(&f.server)
            .await;
        let refused = jobs.drain_if_waiting(ACCOUNT).await.unwrap();
        assert_eq!(refused.refused, 1);
        assert_eq!(refused.outcome(), DrainOutcome::Trouble);
        Mock::given(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text":"resumed"})))
            .expect(1)
            .mount(&f.server)
            .await;
        Mock::given(path("/internal/push"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&f.server)
            .await;
        let resumed = jobs.drain_if_waiting(ACCOUNT).await.unwrap();
        assert_eq!(resumed.done, 1);
        assert_eq!(resumed.outcome(), DrainOutcome::Progress);
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id,status FROM media_transcripts")
            .fetch_all(f.pool())
            .await
            .unwrap();
        assert_eq!(rows, [(id, "done".into())]);
        jobs.close_drain().await.unwrap();
    }
}
