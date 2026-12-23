// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-account client and listener bookkeeping for the scheduler adapter.
//!
//! A Telegram client hands out its update receiver once, so a listener
//! restart needs a fresh client. Closing a listener therefore only joins its
//! task and marks the client as spent. The next attach replaces it under the
//! client lock, after any sweep on that account has finished with it.
use futures_util::future::{BoxFuture, FutureExt, Shared};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use ta_schedule::runtime::{Connection, JobError, JobResult, Listener};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, oneshot},
    task::AbortHandle,
    time::Instant,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// Telegram asked for this many seconds before the next request.
    Flood(u32),
    /// The cause in fixed words, fit for the log.
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Flood(seconds) => write!(f, "rate limited for {seconds} seconds"),
            Self::Other(reason) => f.write_str(reason),
        }
    }
}

pub(super) type Outcome = Result<(), Failure>;

/// Serialize replacement and sweeps per account. Status reads stay
/// synchronous, so the watchdog never waits on a sweep to see a dead listener.
pub(super) struct Slot<C> {
    pub(super) client: AsyncMutex<Option<Arc<C>>>,
    state: Mutex<State>,
}

impl<C> Default for Slot<C> {
    fn default() -> Self {
        Self {
            client: AsyncMutex::new(None),
            state: Mutex::new(State::default()),
        }
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    connected: bool,
    /// The current client already gave its update receiver to a listener.
    spent: bool,
    worker: Option<Worker>,
    retry_after: Option<Instant>,
    /// Why the last job of this account failed, for the line that says so.
    reason: Option<String>,
}

struct Worker {
    stop: Option<oneshot::Sender<()>>,
    ready: Option<oneshot::Receiver<()>>,
    // Joinable by reference: a cancelled close leaves the worker reachable
    // for teardown, so its client reference is never detached.
    done: Shared<BoxFuture<'static, Outcome>>,
    handle: AbortHandle,
    reload: Arc<Notify>,
    generation: u64,
    listened: Arc<AtomicBool>,
    requested: bool,
    /// The log already has the cause of this listener's end.
    told: bool,
}

impl<C> Slot<C> {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Keep the cause of a failure until its event is reported.
    pub(super) fn fail(&self, reason: impl std::fmt::Display) -> JobError {
        self.state().reason = Some(reason.to_string());
        JobError
    }

    pub(super) fn reason(&self) -> Option<String> {
        self.state().reason.clone()
    }

    pub(super) fn take_reason(&self) -> Option<String> {
        self.state().reason.take()
    }

    pub(super) fn connection(&self) -> Connection {
        let state = self.state();
        Connection {
            generation: state.connected.then_some(state.generation),
            connected: state.connected,
            identified: state.connected,
        }
    }

    pub(super) fn listener(&self) -> Listener {
        match &self.state().worker {
            None => Listener::Absent,
            Some(w) if w.handle.is_finished() => Listener::Dead,
            Some(_) => Listener::Running,
        }
    }

    pub(super) fn retry_at(&self) -> Option<Instant> {
        self.state()
            .retry_after
            .filter(|&until| until > Instant::now())
    }

    pub(super) fn flooded(&self) -> bool {
        self.retry_at().is_some()
    }

    /// Never shorten a server-mandated wait that is already pending.
    pub(super) fn defer(&self, seconds: u32) {
        let until = Instant::now() + Duration::from_secs(seconds.into());
        let mut state = self.state();
        state.retry_after = Some(state.retry_after.map_or(until, |t| t.max(until)));
    }

    pub(super) fn spent(&self) -> bool {
        self.state().spent
    }

    /// Call with the client lock held and the slot empty.
    pub(super) fn install(&self, guard: &mut Option<Arc<C>>, client: C) {
        *guard = Some(Arc::new(client));
        let mut state = self.state();
        state.generation += 1;
        state.connected = true;
        state.spent = false;
    }

    /// Take the client for shutdown only when nothing else holds it. On
    /// refusal the slot keeps the client, so no second client can open on
    /// the same session while the first still runs.
    pub(super) fn release(&self, guard: &mut Option<Arc<C>>) -> JobResult<Option<C>> {
        let client = match guard.take().map(Arc::try_unwrap) {
            None => None,
            Some(Ok(client)) => Some(client),
            Some(Err(shared)) => {
                *guard = Some(shared);
                return Err(JobError);
            }
        };
        let mut state = self.state();
        state.connected = false;
        state.spent = false;
        Ok(client)
    }

    /// Call with the client lock held, after cloning the client for `task`.
    pub(super) fn spawn(
        &self,
        task: impl Future<Output = Outcome> + Send + 'static,
        stop: oneshot::Sender<()>,
        ready: oneshot::Receiver<()>,
        reload: Arc<Notify>,
        listened: Arc<AtomicBool>,
    ) -> JobResult {
        let mut state = self.state();
        if state.worker.is_some() {
            return Err(JobError);
        }
        let task = tokio::spawn(task);
        let handle = task.abort_handle();
        let done = task
            .map(|joined| joined.unwrap_or_else(|_| Err(Failure::Other("the task stopped".into()))))
            .boxed()
            .shared();
        state.worker = Some(Worker {
            stop: Some(stop),
            ready: Some(ready),
            done,
            handle,
            reload,
            generation: state.generation,
            listened,
            requested: false,
            told: false,
        });
        Ok(())
    }

    pub(super) fn take_ready(&self) -> Option<oneshot::Receiver<()>> {
        self.state().worker.as_mut().and_then(|w| w.ready.take())
    }

    /// Wait for a listener that ended during its start, and keep the cause.
    pub(super) async fn ended(&self) -> JobError {
        let done = match self.state().worker.as_mut() {
            Some(w) => {
                w.told = true;
                w.done.clone()
            }
            None => return JobError,
        };
        match done.await {
            Ok(()) => self.fail("it stopped before it was ready"),
            Err(failure) => self.fail(failure),
        }
    }

    /// Ask the listener to read its tracked chats again, as 9.x does after
    /// each backup. It keeps its connection, so no reaction is missed. A
    /// request made while it starts is kept until it runs.
    pub(super) fn reload(&self) {
        if let Some(w) = &self.state().worker {
            w.reload.notify_one();
        }
    }

    /// Stop and join the listener without the client lock, so a dead
    /// listener is cleared even while a sweep holds this account's client.
    /// A listener that ended before any stop request is a failure. A flood
    /// during its setup defers the next attempt.
    pub(super) async fn close(&self) -> JobResult {
        let (done, requested) = {
            let mut state = self.state();
            let Some(w) = state.worker.as_mut() else {
                return Ok(());
            };
            w.requested |= !w.handle.is_finished();
            drop(w.stop.take());
            (w.done.clone(), w.requested)
        };
        let outcome = done.clone().await;
        let mut told = false;
        {
            let mut state = self.state();
            if state.worker.as_ref().is_some_and(|w| w.done.ptr_eq(&done)) {
                let w = state.worker.take().expect("checked above");
                told = w.told;
                if w.generation == state.generation && w.listened.load(Ordering::Acquire) {
                    state.spent = true;
                }
            }
        }
        if let Err(Failure::Flood(seconds)) = outcome {
            self.defer(seconds);
        }
        match outcome {
            Ok(()) if requested => Ok(()),
            _ if told => Err(JobError),
            Ok(()) => Err(self.fail("it ended without an error")),
            Err(failure) => Err(self.fail(failure)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    /// Spawn a worker that holds its own client reference, like live::run.
    async fn worker<F>(slot: &Slot<Fake>, listened: bool, body: F) -> oneshot::Sender<()>
    where
        F: FnOnce(oneshot::Receiver<()>) -> BoxFuture<'static, Outcome>,
    {
        let held = slot.client.lock().await.clone().unwrap();
        let (stop, rx) = oneshot::channel();
        let (ready_tx, ready) = oneshot::channel();
        let (gate_tx, gate) = oneshot::channel::<()>();
        let body = body(rx);
        slot.spawn(
            async move {
                let _ = gate.await;
                let outcome = body.await;
                drop((held, ready_tx));
                outcome
            },
            stop,
            ready,
            Arc::default(),
            Arc::new(AtomicBool::new(listened)),
        )
        .unwrap();
        gate_tx
    }

    async fn connected() -> Slot<Fake> {
        let slot = Slot::default();
        slot.install(&mut *slot.client.lock().await, Fake);
        slot
    }

    async fn settle(slot: &Slot<Fake>) {
        while slot.listener() == Listener::Running {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn dead_listener_closes_while_a_sweep_holds_the_client() {
        let slot = connected().await;
        worker(&slot, true, |_| {
            async { Err(Failure::Other("archive operation failed".into())) }.boxed()
        })
        .await
        .send(())
        .unwrap();
        settle(&slot).await;
        assert_eq!(slot.listener(), Listener::Dead);
        let sweep = slot.client.lock().await;
        let closed = tokio::time::timeout(Duration::from_secs(5), slot.close()).await;
        assert_eq!(
            closed.expect("close must not wait for the sweep"),
            Err(JobError)
        );
        assert_eq!(slot.listener(), Listener::Absent);
        assert_eq!(
            slot.take_reason().as_deref(),
            Some("archive operation failed"),
            "the log line of a dead listener gives its cause"
        );
        // The sweep keeps its client; only the next attach replaces it.
        assert!(sweep.is_some());
        assert!(slot.connection().connected);
        assert!(slot.spent());
    }

    /// A listener that ends during its start gives its cause to the line of
    /// the failed start. Its close is not a second failure.
    #[tokio::test]
    async fn a_listener_that_ends_during_its_start_gives_its_cause_once() {
        let slot = connected().await;
        worker(&slot, false, |_| async { Err(Failure::Flood(300)) }.boxed())
            .await
            .send(())
            .unwrap();
        assert!(slot.take_ready().unwrap().await.is_err());
        assert_eq!(slot.ended().await, JobError);
        assert_eq!(
            slot.take_reason().as_deref(),
            Some("rate limited for 300 seconds")
        );
        assert_eq!(slot.close().await, Err(JobError));
        assert_eq!(slot.take_reason(), None);
    }

    #[tokio::test]
    async fn failed_setup_keeps_the_client_and_defers_on_flood() {
        let slot = connected().await;
        worker(&slot, false, |_| async { Err(Failure::Flood(300)) }.boxed())
            .await
            .send(())
            .unwrap();
        settle(&slot).await;
        assert_eq!(slot.close().await, Err(JobError));
        assert!(!slot.spent(), "no receiver was taken, so no reconnect");
        let until = slot.retry_at().expect("flood must defer the restart");
        assert!(until >= Instant::now() + Duration::from_secs(299));
        slot.defer(10);
        assert_eq!(slot.retry_at(), Some(until), "a shorter wait never wins");
    }

    #[tokio::test]
    async fn release_refuses_while_a_listener_holds_the_client() {
        let slot = connected().await;
        let gate = worker(&slot, true, |stop| {
            async move {
                let _ = stop.await;
                Ok(())
            }
            .boxed()
        })
        .await;
        {
            let mut guard = slot.client.lock().await;
            assert!(slot.release(&mut guard).is_err());
            assert!(guard.is_some(), "the slot keeps the client");
            assert!(slot.connection().connected);
        }
        drop(gate);
        assert_eq!(slot.close().await, Ok(()));
        let mut guard = slot.client.lock().await;
        assert!(slot.release(&mut guard).unwrap().is_some());
        assert!(guard.is_none());
        assert!(!slot.connection().connected);
    }

    #[tokio::test]
    async fn a_scope_reload_keeps_the_listener_and_a_self_ended_one_failed() {
        let slot = connected().await;
        worker(&slot, true, |_| async { Ok(()) }.boxed())
            .await
            .send(())
            .unwrap();
        settle(&slot).await;
        assert_eq!(slot.close().await, Err(JobError), "ended without a request");

        let gate = worker(&slot, true, |stop| {
            async move {
                let _ = stop.await;
                Ok(())
            }
            .boxed()
        })
        .await;
        gate.send(()).unwrap();
        slot.reload();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(slot.listener(), Listener::Running);
        let reload = slot.state().worker.as_ref().unwrap().reload.clone();
        let asked = tokio::time::timeout(Duration::from_secs(1), reload.notified());
        assert!(asked.await.is_ok(), "the listener gets the request");
        assert_eq!(slot.close().await, Ok(()));
        assert_eq!(slot.listener(), Listener::Absent);
    }

    #[tokio::test]
    async fn cancelled_close_leaves_the_listener_reachable() {
        let slot = connected().await;
        let (finish, hold) = oneshot::channel::<()>();
        // Finish a started write before honouring the stop request.
        let gate = worker(&slot, true, |_| {
            async move {
                let _ = hold.await;
                Ok(())
            }
            .boxed()
        })
        .await;
        gate.send(()).unwrap();
        let first = tokio::time::timeout(Duration::from_millis(20), slot.close()).await;
        assert!(first.is_err(), "close is still joining");
        assert_ne!(slot.listener(), Listener::Absent);
        {
            let mut guard = slot.client.lock().await;
            assert!(slot.release(&mut guard).is_err(), "the task still holds it");
        }
        finish.send(()).unwrap();
        assert_eq!(slot.close().await, Ok(()));
        assert_eq!(slot.listener(), Listener::Absent);
        let mut guard = slot.client.lock().await;
        assert!(slot.release(&mut guard).unwrap().is_some());
    }
}
