// SPDX-License-Identifier: GPL-3.0-or-later
//! Account-wide reaction pacing and Python-compatible flood recovery.
use crate::{Changes, Source, Store, Time, cutoff, now, wire};
use chrono::TimeDelta;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use ta_backup::Result;
use ta_config::ListenerConfig;
use ta_telegram::{Error, PeerRef};
use tokio::time::{Duration, Instant, sleep_until};

#[derive(Default)]
struct Progress {
    done: BTreeSet<i64>,
    partial: BTreeMap<i64, usize>,
}

impl Progress {
    /// Ok(None) is a cycle of other settings, or an old one.
    fn parse(s: &str, days: f64) -> std::result::Result<Option<Self>, &'static str> {
        let data: Value = serde_json::from_str(s).map_err(|_| "it is not valid JSON")?;
        if data["days"].as_f64() != Some(days) {
            return Ok(None);
        }
        let saved = data["saved_at"]
            .as_str()
            .and_then(|s| Time::parse_from_str(s, "%FT%T%.f").ok())
            .ok_or("it has no valid time")?;
        if now() - saved > TimeDelta::hours(48) {
            return Ok(None);
        }
        let partial = data.get("partial").cloned().unwrap_or(json!({}));
        let (Ok(done), Ok(partial)) = (
            serde_json::from_value(data["done"].clone()),
            serde_json::from_value(partial),
        ) else {
            return Err("its list of chats is not valid");
        };
        Ok(Some(Self { done, partial }))
    }
}

/// The cycle starts again from its first chat.
fn unread(reason: impl std::fmt::Display) {
    ta_say::say!(
        Warn,
        "telegram_backup",
        "Could not load reaction resweep cycle state: {reason}"
    );
}

pub(crate) struct Cycle<'a> {
    cfg: &'a ListenerConfig,
    key: String,
    progress: Progress,
    next: Option<Instant>,
    until: Option<Instant>,
    floods: usize,
}

impl<'a> Cycle<'a> {
    pub async fn load(store: &Store<'_>, cfg: &'a ListenerConfig) -> Self {
        let mut key = "reaction_resweep_cycle_done".to_owned();
        if store.account != 1 {
            key.push_str(&format!("_account_{}", store.account));
        }
        let mut progress = Progress::default();
        if cfg.reaction_resweep_days > 0. {
            match store.meta(&key).await {
                Ok(Some(s)) => match Progress::parse(&s, cfg.reaction_resweep_days) {
                    Ok(saved) => progress = saved.unwrap_or_default(),
                    Err(reason) => unread(reason),
                },
                Ok(None) => {}
                Err(e) => unread(e),
            }
        }
        Self {
            cfg,
            key,
            progress,
            next: None,
            until: None,
            floods: 0,
        }
    }

    async fn pace(&mut self) {
        if let Some(t) = self.next {
            sleep_until(t).await;
        }
        self.next = Duration::try_from_secs_f64(self.cfg.reaction_resweep_batch_delay_seconds)
            .ok()
            .and_then(|d| Instant::now().checked_add(d));
    }

    pub async fn refresh(
        &mut self,
        store: &Store<'_>,
        source: &impl Source,
        peer: PeerRef,
        report: &mut Changes,
    ) -> Result<()> {
        let chat = peer.id.bot_api_dialog_id_unchecked();
        if self.progress.done.contains(&chat) {
            return Ok(());
        }
        if self.floods >= 3 || self.until.is_some_and(|t| t > Instant::now()) {
            report.deferred += 1;
            return Ok(());
        }
        let ids = store
            .ids(
                chat,
                cutoff(self.cfg.reaction_resweep_days),
                None,
                None,
                self.cfg.reaction_resweep_max_per_chat,
                true,
            )
            .await?;
        let skip = self
            .progress
            .partial
            .get(&chat)
            .copied()
            .unwrap_or_default();
        if ids.is_empty() && skip == 0 {
            return Ok(());
        }
        // The offset of the first batch that did not land. A later flood saves
        // the resume point no further than this, so the batch is read again.
        let mut failed: Option<usize> = None;
        let mut logged = false;
        for (index, chunk) in ids[skip.min(ids.len())..].chunks(100).enumerate() {
            let offset = skip + index * 100;
            self.pace().await;
            let mut request = "getMessagesReactions";
            let response = match source.reactions(peer, chunk).await {
                Ok(u) => Ok(wire::updates(peer, chunk, u)),
                Err(e @ Error::Flood { .. }) => Err(e),
                Err(_) => {
                    request = "get_messages";
                    self.pace().await;
                    source.lookup(peer, chunk, true).await.map(|reply| {
                        wire::batch(peer, chunk, &reply)
                            .present
                            .into_iter()
                            .filter_map(|m| Some((m.id(), wire::reactions(m)?)))
                            .collect()
                    })
                }
            };
            let observed = now();
            match response {
                // A rejected write rolls back its own batch only. As in 9.x the
                // other chats go on, and the next cycle retries this batch.
                Ok(updates) => {
                    if let Err(e) = store.refresh(chat, updates, observed).await {
                        // 9.x ends the chat here, so it has one line.
                        if !std::mem::replace(&mut logged, true) {
                            ta_say::say!(
                                Error,
                                "telegram_backup",
                                "Error checking the reactions of a chat: {e}."
                            );
                        }
                        report.failed_batches += 1;
                        failed.get_or_insert(offset);
                    }
                }
                Err(Error::Flood { seconds, .. }) => {
                    let resume = failed.unwrap_or(offset);
                    self.progress.partial.insert(chat, resume);
                    self.floods += 1;
                    self.until = Some(Instant::now() + Duration::from_secs(u64::from(seconds) + 2));
                    report.deferred += 1;
                    self.log_flood(request, seconds);
                    return Ok(());
                }
                // 9.x logs these only with LOG_LEVEL=DEBUG.
                Err(_) => {
                    report.failed_batches += 1;
                    failed.get_or_insert(offset);
                }
            }
        }
        // As in 9.x (telegram_backup.py:4225-4236), only a chat whose batches all
        // landed counts as covered, so a deferred cycle comes back to the others.
        if failed.is_none() {
            self.progress.partial.remove(&chat);
            self.progress.done.insert(chat);
        }
        Ok(())
    }

    fn log_flood(&self, request: &str, seconds: u32) {
        if self.floods >= 3 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Reaction resweep hit a {request} FloodWait ({seconds}s) \u{2014} flood #{} this run; deferring the rest of this run's resweep",
                self.floods
            );
        } else {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Reaction resweep hit a {request} FloodWait ({seconds}s); pausing, will resume once it expires (within this run if it ends sooner)"
            );
        }
    }

    pub async fn finish(self, store: &Store<'_>, deferred: usize) {
        if self.cfg.reaction_resweep_days <= 0. {
            return;
        }
        let data = if deferred == 0 {
            json!({})
        } else {
            json!({"days":self.cfg.reaction_resweep_days,"saved_at":now().format("%FT%T%.6f").to_string(),
                   "done":self.progress.done,"partial":self.progress.partial})
        };
        if let Err(e) = store.save_meta(&self.key, data.to_string()).await {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not persist reaction resweep cycle state: {e}"
            );
        } else if deferred > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Reaction resweep deferred {deferred} dialogs to the next run after FloodWaits; {} dialogs are done this cycle",
                self.progress.done.len()
            );
        }
    }
}
