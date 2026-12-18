// SPDX-License-Identifier: GPL-3.0-or-later
//! Starting and retiring an account's client on tasks the account keeps, so
//! a caller interrupted midway, as by a stop, leaves nothing undrained.
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use ta_schedule::runtime::{JobError, JobResult};
use tokio::{sync::oneshot, task::JoinHandle};

/// Shuts one client down, its runner joined and its update relay drained.
pub(super) type Shutdown<C> = fn(C) -> BoxFuture<'static, ()>;

/// A resume running on its own task. Dropping `stop` ends it, and `task`
/// finishes only once every client it started has shut down or been put
/// in `handoff`. A client stays in `handoff` until its caller takes it, so
/// one whose caller went away is still there for [`stop_start`].
pub(super) struct Starting<C> {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
    handoff: Arc<Mutex<Option<C>>>,
}

/// Resume on a task kept in `starting`. `resume` gets the signal that
/// [`stop_start`] sends to end the resume early.
pub(super) async fn start<C, F>(
    starting: &Mutex<Option<Starting<C>>>,
    resume: impl FnOnce(oneshot::Receiver<()>) -> F,
    shutdown: Shutdown<C>,
) -> JobResult<C>
where
    C: Send + 'static,
    F: Future<Output = JobResult<C>> + Send + 'static,
{
    let (stop, stopped) = oneshot::channel::<()>();
    let (done, result) = oneshot::channel::<JobResult<()>>();
    let handoff = Arc::new(Mutex::new(None));
    let resumed = resume(stopped);
    let held = handoff.clone();
    let task = tokio::spawn(async move {
        let handed = resumed.await.map(|client| {
            *held.lock().unwrap() = Some(client);
        });
        if done.send(handed).is_err() {
            // Nobody waits any more: shut the client down here.
            let unclaimed = held.lock().unwrap().take();
            if let Some(client) = unclaimed {
                shutdown(client).await;
            }
        }
    });
    let previous = starting.lock().unwrap().replace(Starting {
        stop,
        task,
        handoff: handoff.clone(),
    });
    debug_assert!(previous.is_none(), "one start at a time per account");
    let resumed = result.await.unwrap_or(Err(JobError));
    // No await from here on: the client is taken and the start forgotten
    // together, or neither happens.
    let client = resumed.and_then(|()| handoff.lock().unwrap().take().ok_or(JobError));
    starting.lock().unwrap().take();
    client
}

/// Stop and join a start an interrupted caller left running.
pub(super) async fn stop_start<C>(starting: &Mutex<Option<Starting<C>>>, shutdown: Shutdown<C>) {
    let started = starting.lock().unwrap().take();
    if let Some(Starting {
        stop,
        task,
        handoff,
    }) = started
    {
        drop(stop);
        let _ = task.await;
        // Handed over, but its caller went away before taking it.
        let unclaimed = handoff.lock().unwrap().take();
        if let Some(client) = unclaimed {
            shutdown(client).await;
        }
    }
}

/// Shut a replaced client down on a task kept in `retiring`, and wait for
/// it. A caller that goes away meanwhile leaves the task running for
/// [`join_retired`].
pub(super) async fn retire<C: Send + 'static>(
    retiring: &Mutex<Vec<JoinHandle<()>>>,
    old: C,
    shutdown: Shutdown<C>,
) {
    let (done, finished) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        shutdown(old).await;
        drop(done);
    });
    {
        let mut tasks = retiring.lock().unwrap();
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }
    let _ = finished.await;
}

/// Join the shutdowns of replaced clients an interrupted caller left running.
pub(super) async fn join_retired(retiring: &Mutex<Vec<JoinHandle<()>>>) {
    let tasks = std::mem::take(&mut *retiring.lock().unwrap());
    for task in tasks {
        let _ = task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    type Log = Arc<Mutex<Vec<&'static str>>>;

    /// Logs "shutdown" when shut down and "drop" when dropped without it.
    struct Fake {
        log: Log,
        shut: bool,
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            if !self.shut {
                self.log.lock().unwrap().push("drop");
            }
        }
    }

    /// Opened by the test, so a shutdown can be caught midway.
    static GATE: tokio::sync::Notify = tokio::sync::Notify::const_new();

    fn shut(mut client: Fake) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            GATE.notified().await;
            client.shut = true;
            client.log.lock().unwrap().push("shutdown");
        })
    }

    fn shut_at_once(mut client: Fake) -> BoxFuture<'static, ()> {
        client.shut = true;
        client.log.lock().unwrap().push("shutdown");
        Box::pin(async {})
    }

    /// A start whose caller goes away after the client is handed over, but
    /// before the caller takes it, leaves the client for `stop_start` to
    /// shut down, not to drop with its relay undrained.
    #[tokio::test]
    async fn a_client_its_caller_never_took_is_shut_down() {
        let log = Log::default();
        let starting = Mutex::new(None);
        let fake = Fake {
            log: log.clone(),
            shut: false,
        };
        {
            let start = start(&starting, move |_| async move { Ok(fake) }, shut_at_once);
            let mut start = std::pin::pin!(start);
            assert!(futures_util::poll!(start.as_mut()).is_pending());
            // The start task resumes and hands the client over.
            tokio::task::yield_now().await;
        }
        stop_start(&starting, shut_at_once).await;
        assert_eq!(*log.lock().unwrap(), ["shutdown"]);
    }

    /// A replacement whose caller goes away while the old client shuts down
    /// leaves that shutdown running for `join_retired` to finish.
    #[tokio::test]
    async fn a_retiring_client_finishes_its_shutdown_after_its_caller_left() {
        let log = Log::default();
        let retiring = Mutex::new(Vec::new());
        let old = Fake {
            log: log.clone(),
            shut: false,
        };
        {
            let retire = retire(&retiring, old, shut);
            let mut retire = std::pin::pin!(retire);
            assert!(futures_util::poll!(retire.as_mut()).is_pending());
            tokio::task::yield_now().await;
        }
        GATE.notify_one();
        join_retired(&retiring).await;
        assert_eq!(*log.lock().unwrap(), ["shutdown"]);
    }
}
