// SPDX-License-Identifier: GPL-3.0-or-later
//! A reader whose requests a function answers, for the tests of other crates.
//! Requests pass the real retry loop, so its waits are under test too.
use crate::{Backup, Retry, Wire, tl::types::RpcError};
use grammers_client::{
    InvocationError,
    session::{
        BoxFuture,
        storages::{ErasedSession, MemorySession, erase},
    },
};
use std::sync::Arc;

/// `F` gets the request and returns the reply, or the code and name of an RPC
/// error, as in `(420, "FLOOD_WAIT_5")`.
pub struct Mock<F> {
    session: Arc<ErasedSession>,
    answer: F,
}

impl<F: Fn(&[u8]) -> Result<Vec<u8>, (i32, String)> + Sync> Mock<F> {
    pub fn new(answer: F) -> Self {
        Self {
            session: erase(Arc::new(MemorySession::default())),
            answer,
        }
    }

    pub fn backup(&self) -> Backup<'_> {
        Backup {
            wire: self,
            session: &*self.session,
            retry: Retry::default(),
            account: None,
        }
    }
}

impl<F: Fn(&[u8]) -> Result<Vec<u8>, (i32, String)> + Sync> Wire for Mock<F> {
    fn send(&self, _: i32, body: Vec<u8>) -> BoxFuture<'_, grammers_client::Result<Vec<u8>>> {
        let reply = (self.answer)(&body).map_err(|(error_code, error_message)| {
            InvocationError::Rpc(
                RpcError {
                    error_code,
                    error_message,
                }
                .into(),
            )
        });
        Box::pin(std::future::ready(reply))
    }
}
