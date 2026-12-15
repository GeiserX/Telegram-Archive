// SPDX-License-Identifier: GPL-3.0-or-later
use super::slot::{Failure, Outcome};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use ta_backup::{Client, Document, Error, Folder, Message, Result, User};
use ta_config::Config;
use ta_db::Database;
use ta_schedule::runtime::Account;
use ta_telegram::{Account as Telegram, DialogCursor, Folder as TelegramFolder};
use tokio::sync::oneshot;

/// `listened` turns true just before the client hands over its update
/// receiver. Until then a failed setup leaves the client reusable.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    db: Database,
    cfg: Arc<Config>,
    client: Arc<Telegram>,
    account: Account,
    viewer: ta_listener::RealtimeConfig,
    ready: oneshot::Sender<()>,
    mut stop: oneshot::Receiver<()>,
    listened: Arc<AtomicBool>,
) -> Outcome {
    let setup = async {
        let scope = cfg.for_account(account.index).ok_or(Failure::Other)?;
        let listener = ta_listener::Listener::open(db.clone(), scope, client.me().id())
            .await
            .map_err(|_| Failure::Other)?;
        if i64::from(listener.account_id()) != account.id {
            return Err(Failure::Other);
        }
        let listener = listener.with_delivery(viewer).map_err(|_| Failure::Other)?;
        // Optional delivery never blocks capture. Name only the settings.
        for part in listener.disabled_delivery() {
            ta_say::err!("{part}. Archive capture continues.");
        }
        let mut channels = Vec::new();
        for folder in [TelegramFolder::Main, TelegramFolder::Archived] {
            let mut next = Some(DialogCursor::first(folder));
            while let Some(cursor) = next {
                // Keep a flood wait so the watchdog defers the next restart.
                let page = client.backup().dialogs(cursor).await.map_err(|e| match e {
                    ta_telegram::Error::Flood { seconds, .. } => Failure::Flood(seconds),
                    _ => Failure::Other,
                })?;
                channels.extend(page.channel_states());
                next = page.next;
            }
        }
        Ok((listener, channels))
    };
    let (mut listener, channels) = tokio::select! {
        _=&mut stop=>return Ok(()),
        result=setup=>result?,
    };
    listened.store(true, Ordering::Release);
    listener
        .run_when_ready(
            &client,
            &channels,
            &mut LiveOnly,
            async {
                let _ = stop.await;
            },
            || ready.send(()).map_err(|_| ta_listener::Error::Invalid),
        )
        .await
        .map_err(|_| Failure::Other)
}

// Listener::run performs live downloads and rich-message lookups on its
// shared Telegram account. The archive writer also accepts a history client
// for replay. Reject any unexpected fallback instead of returning empty data.
struct LiveOnly;
impl Client for LiveOnly {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        Err(Error::Client)
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        Err(Error::Client)
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        Err(Error::Client)
    }
    async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
        Err(Error::Client)
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        Err(Error::Client)
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        Err(Error::Client)
    }
}
