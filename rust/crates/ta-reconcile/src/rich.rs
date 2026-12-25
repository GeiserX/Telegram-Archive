// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{ReadError, Result, Source, Store, wire};
use std::time::Duration;
use ta_telegram::{PeerRef, tl::enums as e};
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Expansion {
    paused_until: Option<Instant>,
}

impl Expansion {
    // Share the optional read's cooldown across both scans. No writer lock
    // spans an RPC and only a verified tree can change the original reply.
    pub async fn complete(
        &mut self,
        store: &Store<'_>,
        source: &impl Source,
        peer: PeerRef,
        batch: &mut wire::Batch<'_>,
    ) -> Result<()> {
        for &row in &batch.present {
            if self
                .paused_until
                .is_some_and(|until| Instant::now() < until)
            {
                break;
            }
            let e::Message::Message(m) = row else {
                continue;
            };
            let Some(tree @ e::RichMessage::Message(part)) = &m.rich_message else {
                continue;
            };
            let Some(edit) = wire::edit_date(m) else {
                continue;
            };
            if !part.part
                || !m.message.is_empty()
                || !store
                    .needs_edit(peer.id.bot_api_dialog_id_unchecked(), m.id, edit)
                    .await?
            {
                continue;
            }
            let reply = match source.rich(peer, m.id).await {
                Ok(reply) => reply,
                Err(ReadError::Flood { seconds, .. }) => {
                    // The client has logged the pause.
                    self.paused_until = Some(Instant::now() + Duration::from_secs(seconds.into()));
                    break;
                }
                Err(ReadError::Stopped) => continue,
                Err(e) => {
                    ta_capture::rich_failed(&e);
                    continue;
                }
            };
            let fetched = wire::batch(peer, &[m.id], &reply);
            let [e::Message::Message(full)] = fetched.present.as_slice() else {
                continue;
            };
            let Some(whole @ e::RichMessage::Message(body)) = &full.rich_message else {
                continue;
            };
            if full.edit_date != m.edit_date || !full.message.is_empty() || body.part {
                continue;
            }
            let prefix = ta_messages::render_rich_message(&ta_capture::rich_message(tree)).0;
            let value = ta_capture::rich_message(whole);
            if ta_messages::render_rich_message(&value)
                .0
                .starts_with(&prefix)
            {
                batch.expanded.insert(m.id, value);
            }
        }
        Ok(())
    }
}
