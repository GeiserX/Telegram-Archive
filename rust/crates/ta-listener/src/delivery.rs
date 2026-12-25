// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional post-commit delivery. Offline callers never resolve HTTP endpoints.
use crate::{Error, Hook, Listener, NotificationType, RealtimeConfig, Result, names::LIMIT};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use ta_db::Database;
use ta_jobs::{
    Runner,
    transcription::{DrainSettings, ProviderOptions, TranscriptionClient, is_transcribable},
};
use ta_notify::{
    event_webhook::{EventWebhookSender, MAX_WAITED, WebhookConfig, WebhookEvent, WebhookStats},
    realtime::RealtimeNotifier,
};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
    time::timeout,
};

// The same bound as an HTTP viewer push, which 9.x also gives 5 seconds.
const VIEWER_PUSH: Duration = Duration::from_secs(5);
/// The viewer events that wait at most.
const PUSHES: usize = 512;

/// The events for the viewer. One task sends them in order beside the updates,
/// so a viewer that does not answer delays no message.
#[derive(Default)]
struct Pushes {
    queue: Option<mpsc::Sender<(i64, NotificationType, i64, Value)>>,
    task: JoinSet<()>,
    /// The queue was full, and the log says so.
    full: bool,
}

impl Pushes {
    fn send(
        &mut self,
        realtime: &Arc<RealtimeNotifier>,
        event: (i64, NotificationType, i64, Value),
    ) {
        let queue = self.queue.get_or_insert_with(|| {
            let (queue, mut events) = mpsc::channel(PUSHES);
            let realtime = realtime.clone();
            self.task.spawn(async move {
                while let Some((account, kind, chat, data)) = events.recv().await {
                    let push = realtime.notify(kind, chat, Some(account), data);
                    let _ = timeout(VIEWER_PUSH, push).await;
                }
            });
            queue
        });
        if queue.try_send(event).is_ok() {
            self.full &= queue.capacity() < PUSHES / 2;
        } else if !std::mem::replace(&mut self.full, true) {
            ta_say::say!(
                Warn,
                "listener",
                "The viewer takes live updates too slowly. {PUSHES} are waiting, so new ones are skipped. The archive has them all: reload the viewer page to see them."
            );
        }
    }
}

/// Where events go. The lookup of names shares it.
#[derive(Default)]
pub(super) struct Outlet {
    pub local: Option<tokio::sync::broadcast::Sender<Value>>,
    pub realtime: Option<Arc<RealtimeNotifier>>,
    pushes: Pushes,
    /// None without delivery, and while the listener closes it.
    pub hooks: Option<EventWebhookSender>,
    /// Events, by chat and message id, that wait for the sender's name: that of
    /// a new message, then those of its edits and deletion. At most as many as
    /// the sender takes at once.
    pub held: Vec<((i64, i64), Notice)>,
}

impl Outlet {
    pub fn send(&mut self, account: i64, kind: NotificationType, chat: i64, data: Value) {
        if let Some(tx) = &self.local {
            let _ = tx.send(json!({"type":kind,"account_id":account,"data":data}));
        }
        if let Some(realtime) = &self.realtime {
            self.pushes.send(realtime, (account, kind, chat, data));
        }
    }

    /// The lookup of the sender's name ended, with or without one.
    pub fn named(&mut self, key: (i64, i64), name: Option<&str>) {
        for (_, notice) in self.held.iter_mut().filter(|(k, _)| *k == key) {
            let message = &mut notice.message;
            message.unnamed = false;
            message.sender_name = message.sender_name.take().or(name.map(str::to_owned));
        }
        self.settle(key);
    }

    /// The request for the rest of a text ended, with or without it. Without
    /// the name of one, all requests for this message did.
    pub fn completed(&mut self, key: (i64, i64), cut: Option<&str>, text: Option<&str>) {
        for (_, notice) in self.held.iter_mut().filter(|(k, _)| *k == key) {
            let message = &mut notice.message;
            if message.cut.is_none() || (cut.is_some() && message.cut.as_deref() != cut) {
                continue;
            }
            message.cut = None;
            if let Some(text) = text {
                let edited = notice.event == Hook::MessageEdited;
                let old = if edited {
                    &mut notice.new_text
                } else {
                    &mut message.text
                };
                *old = Some(text.to_owned());
            }
        }
        self.settle(key);
    }

    /// Send the events of this message once none waits for a name or a text.
    fn settle(&mut self, key: (i64, i64)) {
        let mut waiting = self.held.iter().filter(|(k, _)| *k == key);
        if !waiting.any(|(_, n)| n.message.waits()) {
            self.release(key, true);
        }
    }

    /// Send the events of this message that wait, in order. The name goes into
    /// those that have none. `waited` is false for an event that did not wait.
    fn release(&mut self, key: (i64, i64), waited: bool) {
        let waiting: Vec<_> = self.held.extract_if(.., |(k, _)| *k == key).collect();
        let Some(hooks) = &mut self.hooks else { return };
        let mut names = waiting
            .iter()
            .map(|(_, n)| n.message.sender_name.as_deref());
        let name = names.find_map(|name| name);
        let mut events = Vec::new();
        for (_, notice) in &waiting {
            let edited = notice.event == Hook::MessageEdited;
            let (text, new_text) = (notice.message.text.as_deref(), notice.new_text.as_deref());
            events.push(WebhookEvent {
                event: notice.event,
                account_id: notice.account,
                chat_id: key.0,
                message_id: key.1,
                chat_title: Some(&notice.title),
                sender_id: notice.message.sender_id,
                sender_name: notice.message.sender_name.as_deref().or(name),
                date: notice.message.date.as_deref(),
                text: if edited { new_text } else { text },
                old_text: text.filter(|_| edited),
                new_text,
                media_type: notice.message.media_type.as_deref(),
                is_outgoing: notice.message.outgoing,
            });
        }
        hooks.fire_in_order(&events, waited);
    }
}

pub(super) struct Notice {
    event: Hook,
    account: i64,
    title: String,
    message: Before,
    new_text: Option<String>,
}

#[derive(Default)]
pub(super) struct Before {
    pub sender_id: Option<i64>,
    pub sender_name: Option<String>,
    pub text: Option<String>,
    pub media_type: Option<String>,
    pub outgoing: bool,
    pub date: Option<String>,
    /// A lookup of the sender's name follows.
    pub unnamed: bool,
    /// The text arrived cut, and this request for the rest of it follows.
    pub cut: Option<String>,
}

impl Before {
    fn waits(&self) -> bool {
        self.unnamed || self.cut.is_some()
    }
}

pub(super) struct Delivery {
    audio: Option<Arc<Audio>>,
    tasks: JoinSet<()>,
    disabled: Vec<DisabledDelivery>,
}

struct Audio {
    account: i64,
    runner: Runner,
    settings: DrainSettings,
    client: Mutex<TranscriptionClient>,
}

impl Delivery {
    // Bound both the retained tasks and concurrent uploads. A busy or stopped
    // worker leaves downloaded media eligible for the scheduled drain.
    pub(super) fn download(&mut self, storage: String, media: &Value) {
        let Some(audio) = &self.audio else { return };
        let Some(kind) = media["type"].as_str() else {
            return;
        };
        if !audio.settings.types.iter().any(|t| t == kind)
            || !is_transcribable(kind, media["mime_type"].as_str())
        {
            return;
        }
        while self.tasks.try_join_next().is_some() {}
        if self.tasks.len() >= 32 {
            return;
        }
        let audio = audio.clone();
        self.tasks.spawn(async move {
            let mut client = audio.client.lock().await;
            if let Err(error) = audio
                .runner
                .download(audio.account, &storage, &mut client, &audio.settings)
                .await
            {
                ta_say::say!(Warn, "listener", "Immediate transcription failed: {error}");
            }
        });
    }
}

/// Optional delivery that [`Listener::with_delivery`] turned off because its
/// settings cannot build a client. Archive capture continues without it.
/// The message names the settings to check and never their values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisabledDelivery {
    EventWebhook,
    ViewerPush,
    Transcription,
}

impl std::fmt::Display for DisabledDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::EventWebhook => {
                "Event webhook disabled: check EVENT_WEBHOOK_URL and EVENT_WEBHOOK_HEADERS"
            }
            Self::ViewerPush => "Viewer push disabled: check VIEWER_HOST and VIEWER_PORT",
            Self::Transcription => {
                "Immediate transcription disabled: check the TRANSCRIPTION_* settings and SSL_CERT_FILE"
            }
        })
    }
}

fn transcription(t: &ta_config::Transcription) -> Option<TranscriptionClient> {
    let options = ProviderOptions {
        provider: serde_json::from_value(json!(t.provider)).ok()?,
        preset: serde_json::from_value(json!(t.preset)).ok()?,
        model: t.model.clone(),
        language: t.language.clone(),
        diarize: t.diarize,
        hotwords: t.hotwords.clone(),
        callback_url: Some(t.callback_url.clone()).filter(|s| !s.is_empty()),
    };
    TranscriptionClient::new(&t.url, &t.api_key, options).ok()
}

impl Listener<'_> {
    /// Enable the configured event webhook and immediate transcription, and
    /// route viewer frames through the archive pool or SQLite HTTP push.
    /// The database connection, never the environment, selects the backend.
    ///
    /// Every part is optional and best effort. A part whose settings passed
    /// config validation but cannot build a client is turned off instead of
    /// failing, so it never stops archive capture. [`Self::disabled_delivery`]
    /// lists those parts for the caller to report.
    pub fn with_delivery(mut self, mut viewer: RealtimeConfig) -> Result<Self> {
        let mut disabled = Vec::new();
        let realtime = Arc::new(match &self.db {
            Database::Postgres(pool) => RealtimeNotifier::postgres(pool.clone()),
            Database::Sqlite(pool) => {
                viewer.db_type = "sqlite".into();
                let options = pool.connect_options();
                let path = options.get_filename();
                viewer.database_url = if path.is_absolute() {
                    format!("sqlite:///{}", path.display())
                } else {
                    String::new()
                };
                RealtimeNotifier::new(viewer).unwrap_or_else(|_| {
                    disabled.push(DisabledDelivery::ViewerPush);
                    RealtimeNotifier::disabled()
                })
            }
        });
        let cfg = self.config.base;
        let hook = &cfg.event_webhook;
        let hooks = EventWebhookSender::new(WebhookConfig {
            enabled: hook.enabled,
            url: hook.url.clone(),
            method: hook.method.clone(),
            headers: hook.headers.clone().into_iter().collect(),
            events: hook
                .events
                .iter()
                .filter_map(|event| match event.as_str() {
                    "message_new" => Some(Hook::MessageNew),
                    "message_edited" => Some(Hook::MessageEdited),
                    "message_deleted" => Some(Hook::MessageDeleted),
                    _ => None,
                })
                .collect(),
            chat_ids: hook.chat_ids.iter().copied().collect(),
            body_template: hook.body_template.clone(),
        })
        .or_else(|_| {
            disabled.push(DisabledDelivery::EventWebhook);
            // A disabled sender has no endpoint to validate.
            EventWebhookSender::new(WebhookConfig::default())
        })
        .map_err(|_| Error::Delivery)?;
        let t = &cfg.transcription;
        let client = if t.enabled && !t.url.is_empty() {
            let client = transcription(t);
            if client.is_none() {
                disabled.push(DisabledDelivery::Transcription);
            }
            client
        } else {
            None
        };
        let audio = client.map(|client| {
            Arc::new(Audio {
                account: self.account_id().into(),
                runner: Runner::new(self.db.clone(), &cfg.media_path)
                    .with_notifier(realtime.clone()),
                settings: DrainSettings {
                    types: t.types.iter().cloned().collect(),
                    max_seconds: Some(t.max_seconds.max(0) as u64),
                    max_upload_mb: t.max_upload_mb_set.then_some(t.max_upload_mb.max(0) as u64),
                    ..Default::default()
                },
                client: Mutex::new(client),
            })
        });
        self.outlet().realtime = Some(realtime);
        self.outlet().hooks = Some(hooks);
        self.delivery = Some(Delivery {
            audio,
            tasks: JoinSet::new(),
            disabled,
        });
        Ok(self)
    }

    /// Optional delivery parts that [`Self::with_delivery`] turned off.
    pub fn disabled_delivery(&self) -> &[DisabledDelivery] {
        match &self.delivery {
            Some(d) => &d.disabled,
            None => &[],
        }
    }

    pub(super) fn emit(&self, kind: NotificationType, chat: i64, data: Value) {
        let account = i64::from(self.account_id());
        self.outlet().send(account, kind, chat, data);
    }

    pub(super) fn wants(&self, event: Hook, chat: i64) -> bool {
        let outlet = self.outlet();
        outlet.hooks.as_ref().is_some_and(|h| h.wants(event, chat))
    }

    /// Queue an event, or let it wait and return true. An unnamed sender's new
    /// message waits for the lookup, and a cut text for its rest. Later events
    /// of that message wait behind it.
    pub(super) async fn webhook(
        &mut self,
        event: Hook,
        key: (i64, i64),
        message: Before,
        new_text: Option<&str>,
    ) -> bool {
        let Ok(title) = self.chat_title(key.0).await else {
            return false;
        };
        let notice = Notice {
            event,
            account: self.account_id().into(),
            title,
            message,
            new_text: new_text.map(str::to_owned),
        };
        let mut outlet = self.outlet();
        // A full wait takes no new message, but still the events of one that waits.
        let held = outlet.held.iter().any(|(k, _)| *k == key);
        let limit = if held { MAX_WAITED - 1 } else { LIMIT };
        let waits = (held || notice.message.waits()) && outlet.held.len() < limit;
        outlet.held.push((key, notice));
        if !waits {
            outlet.release(key, held);
        }
        waits
    }

    pub fn webhook_stats(&mut self) -> WebhookStats {
        let mut outlet = self.outlet();
        outlet.hooks.as_mut().map(|h| h.stats()).unwrap_or_default()
    }

    /// Called by drive on all exits. Standalone apply/recover callers can
    /// finish fast deliveries too, without waiting on stalled services.
    pub async fn close_delivery(&mut self) {
        let (hooks, mut pushes) = {
            let mut outlet = self.outlet();
            while let Some(&(key, _)) = outlet.held.first() {
                outlet.release(key, true);
            }
            // Without its sender the task ends after the last event. A later
            // event starts a new one.
            (outlet.hooks.take(), std::mem::take(&mut outlet.pushes).task)
        };
        if let (Some(d), Some(mut hooks)) = (&mut self.delivery, hooks) {
            let _ = timeout(Duration::from_secs(2), async {
                let hooks = async {
                    hooks.drain().await;
                    while d.tasks.join_next().await.is_some() {}
                };
                tokio::join!(hooks, pushes.join_next());
            })
            .await;
            hooks.close().await;
            d.tasks.shutdown().await;
            pushes.shutdown().await;
            self.outlet().hooks = Some(hooks);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
    use tokio::time::Instant;

    #[tokio::test]
    async fn a_full_wait_takes_only_the_events_of_a_message_that_waits() {
        let cfg = ta_config::Config::from_map([("LISTEN_EDITS", "true")]).unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut l = Listener::open(db, cfg.for_account(1).unwrap(), 100)
            .await
            .unwrap();
        let unnamed = || Before {
            unnamed: true,
            ..Before::default()
        };
        for id in 1..=LIMIT as i64 {
            assert!(l.webhook(Hook::MessageNew, (7, id), unnamed(), None).await);
        }
        assert!(!l.webhook(Hook::MessageNew, (7, 0), unnamed(), None).await);
        let mut edits = 0;
        while l
            .webhook(Hook::MessageEdited, (7, 1), Before::default(), Some("new"))
            .await
        {
            edits += 1;
        }
        // The last edit releases that message, and no other.
        assert_eq!(edits, MAX_WAITED - 1 - LIMIT);
        let outlet = l.outlet();
        assert_eq!(outlet.held.len(), LIMIT - 1);
        assert!(outlet.held.iter().all(|(key, _)| *key != (7, 1)));
    }

    #[tokio::test]
    async fn a_stalled_viewer_holds_back_nothing_and_each_push_ends_at_its_deadline() {
        let cfg = ta_config::Config::from_map([("LISTEN_EDITS", "true")]).unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut listener = Listener::open(db, cfg.for_account(1).unwrap(), 100)
            .await
            .unwrap();
        // A server that accepts the connection and never answers stalls
        // pg_notify until the pool's acquire timeout, an hour here.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let options = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(silent.local_addr().unwrap().port())
            .username("archive")
            .database("archive")
            .ssl_mode(PgSslMode::Disable);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(3600))
            .connect_lazy_with(options);
        listener.outlet().realtime = Some(Arc::new(RealtimeNotifier::postgres(pool)));
        listener.outlet().hooks = EventWebhookSender::new(WebhookConfig::default()).ok();
        listener.delivery = Some(Delivery {
            audio: None,
            tasks: JoinSet::new(),
            disabled: vec![],
        });
        tokio::time::pause();
        let start = Instant::now();
        for _ in 0..PUSHES + 9 {
            listener.emit(NotificationType::Edit, 7, json!({"chat_id":7}));
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        let waiting = |l: &Listener<'_>| {
            let outlet = l.outlet();
            assert!(outlet.pushes.full);
            PUSHES - outlet.pushes.queue.as_ref().unwrap().capacity()
        };
        assert_eq!(waiting(&listener), PUSHES);
        // Unbounded, the first push waits an hour.
        tokio::time::sleep(VIEWER_PUSH * 2 + Duration::from_secs(1)).await;
        assert_eq!(waiting(&listener), PUSHES - 3);
        // One free place is no end of the rush: the log says it once.
        listener.emit(NotificationType::Edit, 7, json!({"chat_id":7}));
        assert_eq!(waiting(&listener), PUSHES - 2);
        let stop = Instant::now();
        listener.close_delivery().await;
        assert!(stop.elapsed() < Duration::from_secs(3));
        assert!(listener.outlet().pushes.queue.is_none());
    }

    /// listener.py:2659. The job ends before a request to the server.
    #[tokio::test]
    async fn a_failed_immediate_transcription_is_one_line() {
        let cfg = ta_config::Config::from_map([
            ("TRANSCRIPTION_ENABLED", "true"),
            ("TRANSCRIPTION_URL", "http://127.0.0.1:9/"),
        ])
        .unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut listener = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
            .await
            .unwrap()
            .with_delivery(RealtimeConfig::default())
            .unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql("ALTER TABLE media RENAME TO media_away")
            .execute(pool)
            .await
            .unwrap();
        let log = ta_say::capture();
        let delivery = listener.delivery.as_mut().unwrap();
        delivery.download(
            "7_1_voice".into(),
            &json!({"type":"voice","mime_type":"audio/ogg"}),
        );
        delivery.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(
            log.take(),
            [
                "WARNING - telegram_archive.listener - Immediate transcription failed: archive database operation failed"
            ]
        );
    }
}
