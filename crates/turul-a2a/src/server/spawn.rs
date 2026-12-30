//! Executor spawn-and-track machinery.
//!
//! Single entry point `spawn_tracked_executor` that:
//!
//! 1. Builds an [`InFlightHandle`] so the executor body can capture
//!    `Arc<InFlightHandle>` via its EventSink.
//! 2. Registers the handle in [`InFlightRegistry`] before the executor
//!    runs, so the `:cancel` handler on this instance sees the live
//!    task immediately.
//! 3. Spawns the executor body in the handle's own scope.
//! 4. Spawns a supervisor task that awaits the executor JoinHandle and
//!    owns a [`SupervisorSentinel`] drop-guard. The sentinel removes
//!    the registry entry and aborts a still-live executor on every
//!    exit path (normal, error, panic).
//! 5. Hands back the yielded oneshot receiver to the caller, which
//!    blocking send awaits with the two-deadline timeout.
//!
//! # Post-execute detection rule
//!
//! After the executor's `execute()` returns, `commit_post_execute`
//! routes the final outcome through the CAS-guarded atomic store:
//!
//! - If the executor used `ctx.events` and committed a terminal, the
//!   sink is closed — nothing more to do.
//! - If the latest status the executor committed through `ctx.events`
//!   is INPUT_REQUIRED / AUTH_REQUIRED and `&mut Task` carries no
//!   terminal or interrupted state of its own, the turn ended on that
//!   interrupt and it stands.
//! - Otherwise, any artifacts the executor appended to `&mut Task`
//!   during execution (direct-task-mutation path) are published via
//!   the sink so they reach the durable event store.
//! - The executor's final status on `&mut Task` drives the framework
//!   commit: terminals → `sink.commit_state_internal(terminal, …)`
//!   (CAS-guarded); interrupted states → the same helper; non-terminal
//!   non-interrupted → the framework forces FAILED with a specific
//!   reason so clients don't hang on a silently-exited executor.
//! - If the executor returned `Err`, the framework commits FAILED
//!   with the error message.
//!
//! This is the invariant: every terminal transition flows through
//! `A2aAtomicStore::update_task_status_with_events`, regardless of
//! whether the executor used the sink directly or mutated `&mut Task`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use tokio::sync::oneshot;
use turul_a2a_types::{Artifact, Message, Task, TaskState};
use turul_rt_core::{CancellationToken, TaskClass};

use crate::error::A2aError;
use crate::event_sink::EventSink;
use crate::executor::{AgentExecutor, ExecutionContext};
use crate::server::Service;
use crate::server::in_flight::{InFlightHandle, InFlightKey, InFlightRegistry, SupervisorSentinel};
use crate::storage::{A2aAtomicStore, A2aCancellationSupervisor, A2aTaskStorage};
use crate::streaming::TaskEventBroker;

/// Shared spawn-path dependencies pulled out of `AppState` to keep the
/// call sites in `router.rs` / `jsonrpc.rs` ergonomic.
///
/// Public so durable-queue consumers outside the core crate (e.g.,
/// `turul-a2a-aws-lambda`'s SQS handler) can construct it from an
/// [`crate::router::AppState`] reference before calling
/// [`run_queued_executor_job`].
#[derive(Clone)]
pub struct SpawnDeps {
    /// Executor that runs the spawned turn.
    pub executor: Arc<dyn AgentExecutor>,
    /// Task persistence the turn reads and writes.
    pub task_storage: Arc<dyn A2aTaskStorage>,
    /// Commits the turn's task, status and event writes atomically.
    pub atomic_store: Arc<dyn A2aAtomicStore>,
    /// Same-instance fanout that the turn's events are published to.
    pub event_broker: TaskEventBroker,
    /// Registry of executors running on this instance, used for cancellation and lookup.
    pub in_flight: Arc<InFlightRegistry>,
    /// Push-delivery dispatcher. Threaded into every
    /// sink constructed here so executor-emitted terminal status
    /// commits fan out to registered push configs.
    pub push_dispatcher: Option<Arc<crate::push::PushDispatcher>>,
    /// Runtime and scope the executor and its supervisor run on.
    pub service: Service,
}

/// Per-spawn scope: identifies the task whose executor we are spawning
/// and the message that triggered it.
///
/// `claims` carries the authenticated JWT claims from the transport
/// layer through to the executor's `ExecutionContext`. All three
/// transports (HTTP, JSON-RPC, gRPC) populate this from the request's
/// authenticated identity; it is `None` when middleware supplied no claims.
///
/// `accepted_output_modes`, `request_metadata` and
/// `activated_extensions` carry
/// `SendMessageConfiguration.accepted_output_modes`,
/// `SendMessageRequest.metadata` and the negotiated extension URIs to
/// the same-named `ExecutionContext` fields on the blocking, streaming
/// and durable-queue paths alike.
///
/// `#[non_exhaustive]`: a durable-queue consumer outside this crate
/// builds one with [`Self::from_queued_job`].
#[non_exhaustive]
pub struct SpawnScope {
    /// Tenant the task belongs to; empty for the default tenant.
    pub tenant: String,
    /// Owner of the task, as established by authentication.
    pub owner: String,
    /// Identifier of the task the executor works on.
    pub task_id: String,
    /// Identifier of the context the task belongs to.
    pub context_id: String,
    /// Message that triggered this executor run.
    pub message: Message,
    /// Authenticated claims passed to the executor, or `None` when middleware supplied none.
    pub claims: Option<serde_json::Value>,
    /// Output media types the client accepted for this request.
    pub accepted_output_modes: Vec<String>,
    /// Metadata the client supplied on the send request.
    pub request_metadata: Option<serde_json::Value>,
    /// URIs of the extensions activated for this request.
    pub activated_extensions: Vec<String>,
}

impl SpawnScope {
    /// The scope a durable-queue consumer runs a dequeued job under: the
    /// job's tenant, owner, task, context, message, claims and request
    /// inputs, as the enqueuing request recorded them.
    ///
    /// # Errors
    ///
    /// Returns the conversion error when the job's message is not a valid
    /// [`Message`].
    pub fn from_queued_job(
        job: &crate::durable_executor::QueuedExecutorJob,
    ) -> Result<Self, turul_a2a_types::A2aTypeError> {
        Ok(Self {
            tenant: job.tenant.clone(),
            owner: job.owner.clone(),
            task_id: job.task_id.clone(),
            context_id: job.context_id.clone(),
            message: Message::try_from(job.message.clone())?,
            claims: job.claims.clone(),
            accepted_output_modes: job.accepted_output_modes.clone(),
            request_metadata: job.request_metadata.clone(),
            activated_extensions: job.activated_extensions.clone(),
        })
    }
}

/// Result of a successful spawn. The caller awaits `yielded_rx`
/// (blocking send) or drops it (non-blocking / streaming send).
pub(crate) struct SpawnResult {
    pub handle: Arc<InFlightHandle>,
    pub yielded_rx: oneshot::Receiver<Task>,
    pub cancellation: CancellationToken,
}

/// The executor's own answer for this message, else the server's default.
fn executor_class(
    executor: &dyn AgentExecutor,
    message: &Message,
    default: TaskClass,
) -> TaskClass {
    // Adopter code, run after the turn is committed: a panic here must not strand the task.
    let asked =
        catch_unwind(AssertUnwindSafe(|| executor.task_class(message))).unwrap_or_else(|_| {
            tracing::error!("task_class panicked");
            None
        });
    match asked {
        Some(class @ (TaskClass::User | TaskClass::Cpu)) => class,
        Some(refused) => {
            tracing::warn!(?refused, used = ?default, "an executor runs as User or Cpu");
            default
        }
        None => default,
    }
}

/// Spawn the executor on a tracked handle.
///
/// Fails with `A2aError::Internal` if an in-flight entry already exists
/// for `(tenant, task_id)` — that would indicate a framework bug
/// (double-spawn for the same task) which must not silently overwrite
/// a live handle.
///
/// `lease_clearer` is set when the executor lease is enabled: once the
/// executor has left the registry having ended its turn through its sink,
/// the supervisor clears the task's lease through it.
pub(crate) fn spawn_tracked_executor(
    deps: SpawnDeps,
    scope: SpawnScope,
    lease_clearer: Option<Arc<dyn A2aCancellationSupervisor>>,
    default_class: TaskClass,
) -> Result<SpawnResult, A2aError> {
    let key: InFlightKey = (scope.tenant.clone(), scope.task_id.clone());

    // Asked first: nothing is registered yet for it to leave behind.
    let class = executor_class(&*deps.executor, &scope.message, default_class);
    let cancellation = CancellationToken::new();
    let (yielded_tx, yielded_rx) = oneshot::channel::<Task>();

    let handle = Arc::new(InFlightHandle::new(
        cancellation.clone(),
        yielded_tx,
        deps.service.clone(),
    ));

    handle.set_identity(scope.owner.clone(), scope.context_id.clone());

    // Register BEFORE spawn so an immediate `:cancel` on this instance
    // can trip the token even if the executor hasn't started running yet.
    deps.in_flight
        .try_insert(key.clone(), handle.clone())
        .map_err(|collision| {
            A2aError::Internal(format!("double-spawn for in-flight task: {collision}"))
        })?;

    // Build the live sink and capture the pieces the executor task
    // needs. The sink holds Arc<InFlightHandle> so `fire_yielded` on
    // terminal/interrupted commit goes through this handle's oneshot.
    let sink = EventSink::new(
        scope.tenant.clone(),
        scope.task_id.clone(),
        scope.context_id.clone(),
        scope.owner.clone(),
        deps.atomic_store.clone(),
        deps.task_storage.clone(),
        deps.event_broker.clone(),
        handle.clone(),
        deps.push_dispatcher.clone(),
    );

    let exec_deps = deps.clone();
    let exec_scope = scope;
    let exec_cancellation = cancellation.clone();
    let exec_sink = sink.clone();

    let executor_jh = handle.spawn_in(class, async move {
        run_executor_for_existing_task(exec_deps, exec_scope, exec_sink, exec_cancellation).await;
    });

    // Supervisor: holds the sentinel that removes the registry entry
    // and aborts a still-live executor on every exit path.
    let sup_registry = deps.in_flight.clone();
    let sup_key = key.clone();
    let sup_handle = handle.clone();
    let sup_sink = sink;
    let lease_tenant = key.0.clone();
    let lease_task_id = key.1.clone();
    deps.service.spawn(async move {
        let _sentinel = SupervisorSentinel::new(sup_registry, sup_key, sup_handle.clone());
        if let Err(e) = executor_jh.await
            && e.is_panic()
        {
            let outcome = if sup_sink.is_closed() {
                "task already terminal".to_string()
            } else {
                match sup_sink
                    .commit_state_internal(TaskState::Failed, Some(agent_text("executor panicked")))
                    .await
                {
                    Ok(_) => "task failed".to_string(),
                    Err(_) if sup_sink.is_closed() => "task already terminal".to_string(),
                    Err(e) => e.to_string(),
                }
            };
            let (tenant, task_id) = key;
            tracing::error!(
                target: "turul_a2a::executor_panic",
                %tenant,
                %task_id,
                %outcome,
                "executor panicked"
            );
        }
        // Clear only when the executor ended its turn through its sink
        // (terminal, or INPUT_REQUIRED/AUTH_REQUIRED; a panic's FAILED goes
        // through the same sink). An executor that exits without ending its
        // turn (aborted by a cancel or the blocking-send deadline) keeps its
        // lease, so the reaper fails the task if the framework's terminal
        // commit never lands. Leave the registry before clearing. A renewal
        // pass that took its registry snapshot earlier can still re-stamp
        // the lease after the clear; the operator contract (every instance
        // runs the lease) covers that window.
        let ended_turn = sup_handle.terminal_committed() || sup_handle.client_held();
        drop(_sentinel);
        if ended_turn
            && let Some(supervisor) = lease_clearer
            && let Err(e) = supervisor
                .supervisor_renew_executor_leases(
                    &lease_tenant,
                    std::slice::from_ref(&lease_task_id),
                    None,
                )
                .await
        {
            tracing::warn!(
                target: "turul_a2a::executor_lease_renew_error",
                tenant = %lease_tenant,
                task_id = %lease_task_id,
                error = %e,
                "clearing executor lease failed"
            );
        }
    });

    Ok(SpawnResult {
        handle,
        yielded_rx,
        cancellation,
    })
}

/// Durable-queue consumer entry: build a fresh EventSink + throwaway
/// InFlightHandle, run the executor body, then apply the post-execute
/// terminal-detection rule. This is the single function the SQS /
/// durable-continuation handler calls per record.
///
/// Creates a local `CancellationToken` the executor observes through
/// `ExecutionContext.cancellation`. There is no registry entry (the
/// SQS invocation is not visible to a concurrent `:cancel` on the
/// same instance) and no yielded-rx awaiter (durable-continuation
/// paths do not block the HTTP response).
pub async fn run_queued_executor_job(deps: SpawnDeps, scope: SpawnScope) {
    let cancellation = CancellationToken::new();
    let (yielded_tx, _yielded_rx) = oneshot::channel::<Task>();
    let in_flight_handle = Arc::new(InFlightHandle::new(
        cancellation.clone(),
        yielded_tx,
        deps.service.clone(),
    ));
    let sink = EventSink::new(
        scope.tenant.clone(),
        scope.task_id.clone(),
        scope.context_id.clone(),
        scope.owner.clone(),
        deps.atomic_store.clone(),
        deps.task_storage.clone(),
        deps.event_broker.clone(),
        in_flight_handle,
        deps.push_dispatcher.clone(),
    );
    run_executor_for_existing_task(deps, scope, sink, cancellation).await;
}

/// Run the executor body for an already-created task.
///
/// Shared by the local spawn path (`spawn_tracked_executor`) and the
/// SQS-dispatch path (`LambdaA2aHandler::handle_sqs`) so both share the
/// same load → execute → post-execute-detection flow. The caller owns
/// constructing `sink` and `cancellation`; this function loads the
/// task, builds the `ExecutionContext`, drives `execute`, and applies
/// the post-execute terminal-detection rule.
///
/// Threads `scope.claims` into `ExecutionContext.claims` so executors
/// observe the authenticated JWT claims on every transport path.
pub(crate) async fn run_executor_for_existing_task(
    deps: SpawnDeps,
    scope: SpawnScope,
    sink: EventSink,
    cancellation: CancellationToken,
) {
    let SpawnScope {
        tenant,
        owner,
        task_id,
        context_id,
        message,
        claims,
        accepted_output_modes,
        request_metadata,
        activated_extensions,
    } = scope;

    let mut task = match deps
        .task_storage
        .get_task(&tenant, &task_id, &owner, None)
        .await
    {
        Ok(Some(t)) => t,
        Ok(None) => {
            // Task vanished between the create and the spawn body —
            // commit FAILED to the sink so any awaiter gets a response.
            let _ = sink
                .commit_state_internal(
                    TaskState::Failed,
                    Some(agent_text(
                        "framework: task not found when executor body started",
                    )),
                )
                .await;
            return;
        }
        Err(e) => {
            let _ = sink
                .commit_state_internal(
                    TaskState::Failed,
                    Some(agent_text(&format!(
                        "framework: failed to load task in executor body: {e}"
                    ))),
                )
                .await;
            return;
        }
    };

    // Per-index (artifact_id, part_count) snapshot pre-execute. The
    // post-execute detection rule diffs this against the final task
    // state to emit `ArtifactUpdate` events for anything the executor
    // appended or extended via direct-task-mutation. Index-based (not
    // id-based) so executors that extend the parts of an existing
    // artifact — the streaming-chunk pattern under direct mutation —
    // are observed as append=true emits, not silently dropped.
    let start_artifact_sigs: Vec<(String, usize)> = task
        .artifacts()
        .iter()
        .map(|a| (a.artifact_id.clone(), a.parts.len()))
        .collect();

    let ctx = ExecutionContext {
        owner,
        tenant: if tenant.is_empty() {
            None
        } else {
            Some(tenant.clone())
        },
        task_id: task_id.clone(),
        context_id: Some(context_id),
        claims,
        cancellation,
        events: sink.clone(),
        accepted_output_modes,
        request_metadata,
        activated_extensions,
    };

    let result = deps.executor.execute(&mut task, &message, &ctx).await;

    commit_post_execute(&sink, &task, &start_artifact_sigs, result).await;
}

/// Commits the state the executor left once `execute` returns: the
/// post-execute detection rule.
///
/// Routes direct-task-mutation executors through the CAS-guarded
/// atomic-store paths so every terminal transition is observable
/// through the same contract that sink users already honour. Artifact
/// diffs found on `&mut Task` are published before the final status
/// commit so streaming subscribers see the artifacts before the
/// terminal event.
pub(crate) async fn commit_post_execute(
    sink: &EventSink,
    task: &Task,
    start_artifact_sigs: &[(String, usize)],
    execute_result: Result<(), A2aError>,
) {
    if sink.is_closed() {
        // Executor drove its own lifecycle via the sink. Nothing to do.
        return;
    }

    // Diff the per-index (id, part_count) signature to publish any
    // artifacts the executor added or extended via direct mutation of
    // `&mut Task`:
    //
    // - index beyond the pre-execute length → brand-new artifact,
    //   emit with `append=false`.
    // - same index, same id, more parts → parts appended in place,
    //   emit the tail with `append=true` so storage extends the
    //   existing artifact's parts (matching the streaming-chunk
    //   semantics of [`EventSink::emit_artifact`]).
    // - any other mutation pattern at an existing index (id replaced
    //   in place, parts truncated) is anti-pattern for direct-
    //   mutation executors; such executors should drive artifacts
    //   through `ctx.events.emit_artifact` instead. This diff does
    //   not try to reproduce those mutations.
    for (i, pb_artifact) in task.artifacts().iter().enumerate() {
        let current_id = &pb_artifact.artifact_id;
        let current_len = pb_artifact.parts.len();
        match start_artifact_sigs.get(i) {
            None => {
                let wrapper: Artifact = pb_artifact.clone().into();
                let _ = sink.emit_artifact(wrapper, false, true).await;
            }
            Some((prev_id, prev_len)) if prev_id == current_id && current_len > *prev_len => {
                // Parts appended to the same artifact — emit only
                // the tail as an `append=true` chunk so storage does
                // not duplicate the original parts.
                let mut tail = pb_artifact.clone();
                tail.parts = tail.parts.split_off(*prev_len);
                let wrapper: Artifact = tail.into();
                let _ = sink.emit_artifact(wrapper, true, true).await;
            }
            Some(_) => {
                // Unchanged, truncated, or identity-swapped at this
                // index — see the comment above; the detection rule
                // does not publish those cases.
            }
        }
        if sink.is_closed() {
            return;
        }
    }

    match execute_result {
        Err(e) => {
            // Executor returned Err — framework commits FAILED with the
            // error text so the client sees a real reason.
            let _ = sink
                .commit_state_internal(
                    TaskState::Failed,
                    Some(agent_text(&format!("executor error: {e}"))),
                )
                .await;
        }
        Ok(()) => {
            let state_opt = task.status().and_then(|s| s.state().ok());
            let message_opt = task
                .status()
                .and_then(|s| s.as_proto().message.clone())
                .and_then(|pb_msg| Message::try_from(pb_msg).ok());

            match state_opt {
                Some(s) if turul_a2a_types::state_machine::is_terminal(s) => {
                    // Terminal via direct-task-mutation: route through
                    // the CAS-guarded helper. The message (if the
                    // executor set one) is preserved verbatim.
                    let _ = sink.commit_state_internal(s, message_opt).await;
                }
                Some(TaskState::InputRequired) | Some(TaskState::AuthRequired) => {
                    // Interrupted via direct-task-mutation. Same path;
                    // the sink fires yielded so a blocking caller
                    // observes the interrupt.
                    let _ = sink
                        .commit_state_internal(state_opt.unwrap(), message_opt)
                        .await;
                }
                Some(TaskState::Submitted) | Some(TaskState::Working) | None
                    if sink.is_interrupted() =>
                {
                    // The executor raised INPUT_REQUIRED / AUTH_REQUIRED
                    // through the sink and returned: the turn ended on
                    // that interrupt, which is already committed.
                }
                Some(TaskState::Submitted) | Some(TaskState::Working) | None => {
                    // Executor returned without reaching a terminal or
                    // interrupted state AND without using the sink.
                    // Force FAILED so the client doesn't hang.
                    let _ = sink
                        .commit_state_internal(
                            TaskState::Failed,
                            Some(agent_text(
                                "executor returned without reaching terminal \
                                 state and without emitting events",
                            )),
                        )
                        .await;
                }
                Some(_) => {
                    // Unknown future TaskState variant. Safe default:
                    // force FAILED with a descriptive reason.
                    let _ = sink
                        .commit_state_internal(
                            TaskState::Failed,
                            Some(agent_text(
                                "executor returned with an unrecognised task \
                                 state; framework forced FAILED",
                            )),
                        )
                        .await;
                }
            }
        }
    }
}

pub(crate) fn agent_text(text: &str) -> Message {
    Message::new(
        uuid::Uuid::now_v7().to_string(),
        turul_a2a_types::Role::Agent,
        vec![turul_a2a_types::Part::text(text.to_string())],
    )
}

#[cfg(test)]
mod class_tests {
    use async_trait::async_trait;
    use turul_a2a_types::Part;

    use super::*;

    struct Answers(Option<TaskClass>);

    #[async_trait]
    impl AgentExecutor for Answers {
        async fn execute(
            &self,
            _task: &mut Task,
            _message: &Message,
            _ctx: &ExecutionContext,
        ) -> Result<(), A2aError> {
            Ok(())
        }

        fn task_class(&self, _message: &Message) -> Option<TaskClass> {
            self.0
        }

        fn agent_card(&self) -> turul_a2a_proto::AgentCard {
            turul_a2a_proto::AgentCard::default()
        }
    }

    #[test]
    fn the_executors_answer_wins_over_the_applications() {
        let message = Message::new("m", turul_a2a_types::Role::User, vec![Part::text("x")]);
        let chosen = |answer, default| executor_class(&Answers(answer), &message, default);
        assert_eq!(
            chosen(Some(TaskClass::Cpu), TaskClass::User),
            TaskClass::Cpu
        );
        assert_eq!(
            chosen(Some(TaskClass::User), TaskClass::Cpu),
            TaskClass::User
        );
        assert_eq!(chosen(None, TaskClass::Cpu), TaskClass::Cpu);
        assert_eq!(
            chosen(Some(TaskClass::Control), TaskClass::Cpu),
            TaskClass::Cpu
        );
        assert_eq!(
            chosen(Some(TaskClass::Blocking), TaskClass::User),
            TaskClass::User
        );
    }
}
