// SPDX-License-Identifier: GPL-3.0-or-later
//! Names for people that an update identifies only by id (#1026).
use ta_telegram::{Backup, PeerId, Result, tl::types};

/// Looks up one person through the receiving account's own client.
pub trait Senders: Sync {
    fn sender(
        &self,
        chat: i64,
        message: i32,
        user: i64,
    ) -> impl Future<Output = Result<Option<types::User>>> + Send;
}

impl Senders for Backup<'_> {
    async fn sender(&self, chat: i64, message: i32, user: i64) -> Result<Option<types::User>> {
        let Some(chat) = PeerId::from_bot_api_dialog_id(chat) else {
            return Ok(None);
        };
        Backup::sender(self, chat, message, user).await
    }
}

/// The one consumer of an account's rows without a name. It does nothing yet.
pub struct SenderLookup;

impl SenderLookup {
    /// Look up names as messages arrive. Run it beside `drive`.
    pub async fn run(self, _: &impl Senders) {
        std::future::pending().await
    }

    /// Look up every waiting person, then return.
    pub async fn settle(&mut self, _: &impl Senders) {}
}
