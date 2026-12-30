//! Stopping a server without leaving a task that looks like it is still running.

use std::future::Future;
use std::sync::{Arc, Mutex};

use event_listener::Event;
use turul_a2a_types::{TaskState, TaskStatus};
use turul_rt_core::Duration;

use super::in_flight::{InFlightHandle, InFlightKey};
use super::service::Service;
use crate::error::A2aError;
use crate::router::{AppState, commit_framework_terminal};
use crate::storage::A2aStorageError;

/// How long an aborted executor is given to stop. An abort takes effect when the executor
/// next yields.
const ABORT_WAIT: Duration = Duration::from_secs(1);

/// How long, beyond the abort grace, the sends still running are given to answer.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// Lets sends in until shutdown begins, and counts those still on their way to an executor.
/// It is not a load limit.
#[derive(Clone, Default)]
pub(crate) struct Admission {
    gate: Arc<Gate>,
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    released: Event,
}

#[derive(Default)]
struct GateState {
    closed: bool,
    held: usize,
}

/// Held by a send from before its first write until its executor is registered or its job
/// is queued.
pub(crate) struct AdmissionGuard {
    gate: Arc<Gate>,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.gate.lock().held -= 1;
        self.gate.released.notify(usize::MAX);
    }
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().expect("admission gate poisoned")
    }
}

impl Admission {
    pub(crate) fn enter(&self) -> Result<AdmissionGuard, A2aError> {
        let mut state = self.gate.lock();
        if state.closed {
            return Err(A2aError::ShuttingDown);
        }
        state.held += 1;
        Ok(AdmissionGuard {
            gate: Arc::clone(&self.gate),
        })
    }

    pub(crate) fn close(&self) {
        self.gate.lock().closed = true;
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.gate.lock().closed
    }

    fn is_idle(&self) -> bool {
        self.gate.lock().held == 0
    }

    /// Resolves once no send holds a guard.
    pub(crate) async fn idle(&self) {
        loop {
            // Listen before looking, so that a release in between is not lost.
            let released = self.gate.released.listen();
            if self.is_idle() {
                return;
            }
            released.await;
        }
    }
}

async fn within(service: &Service, limit: Duration, work: impl Future<Output = ()>) {
    tokio::select! {
        () = work => {}
        () = service.sleep(limit) => {}
    }
}

/// Wait for the admitted sends and the executors for up to `grace`, then cancel, then abort,
/// and fail the tasks whose executors had to be stopped. Admission must already be closed.
///
/// Returns within `grace` plus [`overtime`], whatever storage and executors do.
pub(crate) async fn drain(state: &AppState, grace: Duration) {
    let service = &state.service;
    within(service, grace, async {
        service.admission().idle().await;
        state.in_flight.wait_empty().await;
    })
    .await;

    let mut finished = false;
    within(service, overtime(state), async {
        stop_remaining(state).await;
        // A blocking send reads its task's outcome a little after the executor has gone.
        service.answering().idle().await;
        finished = true;
    })
    .await;
    if !finished {
        tracing::error!(
            executors = state.in_flight.len(),
            "shutdown gave up on work that did not finish"
        );
    }
}

/// How long after the grace shutdown may take to stop executors, fail their tasks and let
/// the sends answer.
pub(crate) fn overtime(state: &AppState) -> Duration {
    state
        .runtime_config
        .timeout_abort_grace
        .saturating_add(ABORT_WAIT)
        .saturating_add(ANSWER_WAIT)
}

/// Cancel, abort and fail until no send is on its way and every executor has been dealt
/// with. A send admitted before closing may register its executor after the grace.
async fn stop_remaining(state: &AppState) {
    let service = &state.service;
    let registry = &state.in_flight;
    let admission = service.admission();
    // Holding the handles keeps a later one from being taken for one already dealt with.
    let mut stopped: Vec<Arc<InFlightHandle>> = Vec::new();
    loop {
        let idle = admission.is_idle();
        let running: Vec<_> = registry
            .entries()
            .into_iter()
            .filter(|(_, handle)| !stopped.iter().any(|seen| Arc::ptr_eq(seen, handle)))
            .collect();
        if running.is_empty() {
            if idle {
                return;
            }
            admission.idle().await;
            continue;
        }
        for (_, handle) in &running {
            stopped.push(Arc::clone(handle));
            handle.cancellation.cancel();
        }
        within(
            service,
            state.runtime_config.timeout_abort_grace,
            registry.wait_empty(),
        )
        .await;
        for (key, handle) in &running {
            if registry
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(&current, handle))
            {
                handle.abort();
            }
        }
        within(service, ABORT_WAIT, registry.wait_empty()).await;
        futures::future::join_all(
            running
                .iter()
                .map(|(key, handle)| fail_unfinished(state, key, handle)),
        )
        .await;
    }
}

/// Commit FAILED for a task whose executor was stopped, unless the task finished or is
/// waiting on its client.
async fn fail_unfinished(state: &AppState, key: &InFlightKey, handle: &InFlightHandle) {
    let (tenant, task_id) = key;
    let Some((owner, context_id)) = handle.identity() else {
        return;
    };
    if handle.terminal_committed() {
        return;
    }
    let current = match state
        .task_storage
        .get_task(tenant, task_id, owner, None)
        .await
    {
        Ok(Some(task)) => task.status().and_then(|s| s.state().ok()),
        Ok(None) => return,
        Err(error) => {
            tracing::error!(%tenant, %task_id, %error, "could not read a task at shutdown");
            return;
        }
    };
    if current.is_some_and(|s| {
        turul_a2a_types::state_machine::is_terminal(s)
            || matches!(s, TaskState::InputRequired | TaskState::AuthRequired)
    }) {
        return;
    }
    let status = TaskStatus::new(TaskState::Failed)
        .with_message(crate::server::spawn::agent_text("server shut down"));
    match commit_framework_terminal(state, tenant, owner, task_id, context_id, status).await {
        Ok((task, _)) => {
            handle.fire_yielded(task);
        }
        // Another writer's terminal won.
        Err(
            error @ (A2aStorageError::TerminalState { .. }
            | A2aStorageError::TerminalStateAlreadySet { .. }),
        ) => tracing::debug!(%tenant, %task_id, %error, "no shutdown terminal written"),
        Err(error) => {
            tracing::error!(%tenant, %task_id, %error, "could not fail a task at shutdown");
        }
    }
}
