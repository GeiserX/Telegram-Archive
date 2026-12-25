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
use tokio::sync::{Notify, oneshot};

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
    reload: Arc<Notify>,
) -> Outcome {
    let setup = async {
        let scope = cfg
            .for_account(account.index)
            .ok_or_else(|| other("the account is not configured"))?;
        let listener = ta_listener::Listener::open(db.clone(), scope, client.me().id())
            .await
            .map_err(other)?;
        if i64::from(listener.account_id()) != account.id {
            return Err(other("account identity did not match"));
        }
        let listener = listener.with_delivery(viewer).map_err(other)?;
        // Optional delivery never blocks capture. Name only the settings.
        for part in listener.disabled_delivery() {
            ta_say::say!(Warn, "listener", "{part}. Archive capture continues.");
        }
        let mut channels = Vec::new();
        for folder in [TelegramFolder::Main, TelegramFolder::Archived] {
            let mut next = Some(DialogCursor::first(folder));
            while let Some(cursor) = next {
                // Keep a flood wait so the watchdog defers the next restart.
                let page = client
                    .backup()
                    .dialogs(cursor)
                    .await
                    .map_err(|e| stopped_listening(e.into()))?;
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
    let scope = listener.scope_reload();
    let reloads = async {
        loop {
            reload.notified().await;
            scope.request();
        }
    };
    let mut history = LiveOnly;
    let run = listener.run_when_ready(
        &client,
        &channels,
        &mut history,
        async {
            let _ = stop.await;
        },
        || ready.send(()).map_err(|_| ta_listener::Error::Invalid),
    );
    tokio::select! {
        // A request for a new chat list goes to the listener before its next
        // update. This arm then waits again, so it never holds back the other.
        biased;
        () = reloads => unreachable!(),
        result = run => result.map_err(stopped_listening),
    }
}

fn stopped_listening(e: ta_listener::Error) -> Failure {
    match e {
        ta_listener::Error::Telegram(ta_telegram::Error::Flood { seconds, .. }) => {
            Failure::Flood(seconds)
        }
        ta_listener::Error::Telegram(e) => other(ta_capture::reason(&e)),
        e => other(e),
    }
}

fn other(reason: impl std::fmt::Display) -> Failure {
    Failure::Other(reason.to_string())
}

// Listener::run performs live downloads and rich-message lookups on its
// shared Telegram account. The archive writer also accepts a history client
// for replay. Reject any unexpected fallback instead of returning empty data.
pub(crate) struct LiveOnly;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A flood that ends the run keeps its wait, as one during setup does,
    /// so the watchdog defers the restart.
    #[test]
    fn a_flood_that_ends_the_listener_keeps_its_wait() {
        let flood = ta_telegram::Error::Flood {
            seconds: 120,
            premium: false,
        };
        assert!(matches!(
            stopped_listening(ta_listener::Error::Telegram(flood)),
            Failure::Flood(120)
        ));
        assert_eq!(
            stopped_listening(ta_listener::Error::Invalid).to_string(),
            "invalid listener account or update"
        );
        // An I/O error can carry a path with a name in it.
        let file = std::io::Error::other("/home/someone/session");
        assert_eq!(
            stopped_listening(ta_listener::Error::Telegram(file.into())).to_string(),
            "I/O error (Other)"
        );
    }
}
