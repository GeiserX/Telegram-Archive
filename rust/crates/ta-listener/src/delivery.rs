// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional post-commit delivery. Offline callers never resolve HTTP endpoints.
use crate::{Error, Hook, Listener, NotificationType, RealtimeConfig, Result};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use ta_db::Database;
use ta_jobs::{
    Runner,
    transcription::{DrainSettings, ProviderOptions, TranscriptionClient, is_transcribable},
};
use ta_notify::{
    event_webhook::{EventWebhookSender, WebhookConfig, WebhookEvent, WebhookStats},
    realtime::RealtimeNotifier,
};
use tokio::{sync::Mutex, task::JoinSet, time::timeout};

// The same bound as an HTTP viewer push, which 9.x also gives 5 seconds.
const VIEWER_PUSH: Duration = Duration::from_secs(5);

/// Where viewer events go. The lookup of names shares it.
#[derive(Clone, Default)]
pub(super) struct Outlet {
    pub local: Option<tokio::sync::broadcast::Sender<Value>>,
    pub realtime: Option<Arc<RealtimeNotifier>>,
}

impl Outlet {
    pub async fn send(&self, account: i64, kind: NotificationType, chat: i64, data: Value) {
        if let Some(tx) = &self.local {
            let _ = tx.send(json!({"type":kind,"account_id":account,"data":data}));
        }
        if let Some(realtime) = &self.realtime {
            // A stalled pg_notify must not hold the envelope's checkpoint.
            let notify = realtime.notify(kind, chat, Some(account), data);
            let _ = timeout(VIEWER_PUSH, notify).await;
        }
    }
}

pub(super) struct Before {
    pub sender_id: Option<i64>,
    pub sender_name: Option<String>,
    pub text: Option<String>,
    pub media_type: Option<String>,
}

pub(super) struct Delivery {
    hooks: EventWebhookSender,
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
            let _ = audio
                .runner
                .download(audio.account, &storage, &mut client, &audio.settings)
                .await;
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
                "Immediate transcription disabled: check the TRANSCRIPTION_* settings"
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
        self.delivery = Some(Delivery {
            hooks,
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

    pub(super) async fn emit(&self, kind: NotificationType, chat: i64, data: Value) {
        let account = i64::from(self.account_id());
        let outlet = Outlet::of(&self.outlet);
        outlet.send(account, kind, chat, data).await;
    }

    pub(super) fn wants(&self, event: Hook, chat: i64) -> bool {
        self.delivery
            .as_ref()
            .is_some_and(|d| d.hooks.wants(event, chat))
    }

    pub(super) async fn webhook(
        &mut self,
        event: Hook,
        chat_id: i64,
        message_id: i64,
        prior: Before,
        date: Option<&str>,
        new_text: Option<&str>,
    ) {
        let Ok(title) = self.chat_title(chat_id).await else {
            return;
        };
        let account_id = self.account_id().into();
        if let Some(d) = &mut self.delivery {
            d.hooks.fire(&WebhookEvent {
                event,
                account_id,
                chat_id,
                message_id,
                chat_title: Some(&title),
                sender_id: prior.sender_id,
                sender_name: prior.sender_name.as_deref(),
                date,
                text: if event == Hook::MessageEdited {
                    new_text
                } else {
                    prior.text.as_deref()
                },
                old_text: if event == Hook::MessageEdited {
                    prior.text.as_deref()
                } else {
                    None
                },
                new_text,
                media_type: prior.media_type.as_deref(),
            });
        }
    }

    pub fn webhook_stats(&mut self) -> WebhookStats {
        self.delivery
            .as_mut()
            .map(|d| d.hooks.stats())
            .unwrap_or_default()
    }

    /// Called by drive on all exits. Standalone apply/recover callers can
    /// finish fast deliveries too, without waiting on stalled services.
    pub async fn close_delivery(&mut self) {
        if let Some(d) = &mut self.delivery {
            let _ = timeout(Duration::from_secs(2), async {
                d.hooks.drain().await;
                while d.tasks.join_next().await.is_some() {}
            })
            .await;
            d.hooks.close().await;
            d.tasks.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
    use tokio::time::Instant;

    #[tokio::test]
    async fn emit_gives_up_on_a_stalled_viewer_push_at_its_deadline() {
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
        listener.delivery = Some(Delivery {
            hooks: EventWebhookSender::new(WebhookConfig::default()).unwrap(),
            audio: None,
            tasks: JoinSet::new(),
            disabled: vec![],
        });
        tokio::time::pause();
        let start = Instant::now();
        listener
            .emit(NotificationType::Edit, 7, json!({"chat_id":7}))
            .await;
        // Tokio rounds a deadline up to the next millisecond, so the bound
        // ends just after 5 seconds. Unbounded, the push waits an hour. An
        // emit that never tried the push would return at once.
        let elapsed = start.elapsed();
        assert!(elapsed >= VIEWER_PUSH, "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
    }
}
