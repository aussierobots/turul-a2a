//! Where the server's background work runs and whose clock it uses.

use std::future::Future;
use turul_rt_core::TaskClass;

use turul_rt_core::{
    CancellationToken, Duration, Instant, JoinError, JoinHandle, RuntimeHandle, ScopeHandle, Sleep,
    TaskScope,
};

use super::shutdown::Admission;

/// The runtime and task scope that executors, commits and background loops run on.
///
/// Everything spawned through it stops when the [`TaskScope`] it was made with is cancelled or
/// dropped. Cloning shares the scope and owns nothing.
#[derive(Clone)]
pub struct Service {
    runtime: RuntimeHandle,
    scope: ScopeHandle,
    admission: Admission,
    /// Counts the sends still running, so that shutdown lets them answer.
    answering: Admission,
    closing: CancellationToken,
}

impl Service {
    /// Opens a scope on `runtime`. The caller keeps the returned [`TaskScope`] for as long as
    /// work started through the `Service` should run.
    pub fn on(runtime: RuntimeHandle) -> (TaskScope, Self) {
        let scope = runtime.scope();
        let service = Self {
            scope: scope.handle(),
            runtime,
            admission: Admission::default(),
            answering: Admission::default(),
            closing: CancellationToken::new(),
        };
        (scope, service)
    }

    pub(crate) fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.scope.spawn(future)
    }

    pub(crate) fn spawn_in<F>(&self, class: TaskClass, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.scope.task().class(class).spawn(future)
    }

    /// Run a request's work in `class` so that it does not depend on its caller staying connected. Once shutdown
    /// has begun it runs on the caller, where it is refused before writing anything.
    pub(crate) async fn run_detached<F>(
        &self,
        class: TaskClass,
        work: F,
    ) -> Result<F::Output, JoinError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        match self.answering.enter() {
            Ok(answering) if !self.admission.is_closed() => {
                self.spawn_in(class, async move {
                    let _answering = answering;
                    work.await
                })
                .await
            }
            _ => Ok(work.await),
        }
    }

    pub(crate) fn admission(&self) -> &Admission {
        &self.admission
    }

    pub(crate) fn answering(&self) -> &Admission {
        &self.answering
    }

    /// Cancelled when shutdown begins.
    pub(crate) fn closing(&self) -> &CancellationToken {
        &self.closing
    }

    /// Refuse further sends and end the streams that are open.
    pub(crate) fn close(&self) {
        self.admission.close();
        self.closing.cancel();
    }

    /// A scope that can be cancelled alone and is cancelled with this one.
    pub(crate) fn child_scope(&self) -> TaskScope {
        self.scope.child()
    }

    pub(crate) fn now(&self) -> Instant {
        self.runtime.now()
    }

    pub(crate) fn sleep_until(&self, deadline: Instant) -> Sleep {
        self.runtime.sleep_until(deadline)
    }

    /// The instant `duration` from now. A duration too large to represent means a deadline
    /// that never arrives in practice.
    pub(crate) fn after(&self, duration: Duration) -> Instant {
        const NEVER: Duration = Duration::from_secs(30 * 365 * 24 * 60 * 60);
        let now = self.now();
        now.checked_add(duration).unwrap_or_else(|| now + NEVER)
    }

    pub(crate) fn sleep(&self, duration: Duration) -> Sleep {
        self.sleep_until(self.after(duration))
    }
}
