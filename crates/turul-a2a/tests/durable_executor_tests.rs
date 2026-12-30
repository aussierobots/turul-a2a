//! Durable executor continuation tests.
//!
//! Core-crate coverage (no Lambda feature required):
//!
//! - Envelope round-trip preserves all fields including `claims`.
//! - Claims thread through to the executor on BOTH the blocking-send
//!   path and the durable-queue path.
//! - Oversize payload does not create a task (preflight).
//! - Enqueue-failure compensates to FAILED with reason message and
//!   returns the enqueue error; no executor is registered.
//! - Pending-dispatch marker write is skipped when zero push configs
//!   are registered for the task.
//! - Message text, task id and context id survive enqueue → dequeue.
//!
//! The SQS dequeue contract (cancel marker, races, duplicates, batch
//! failures) is tested in the Lambda crate, `tests/sqs_durable_tests.rs`.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use common::Oneshot as _;
use http::Request;
use turul_http::Body;

use turul_a2a::durable_executor::{DurableExecutorQueue, QueueError, QueuedExecutorJob};
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::router::AppState;
use turul_a2a::server::RuntimeConfig;
use turul_a2a::server::in_flight::InFlightRegistry;
use turul_a2a::storage::{A2aAtomicStore, A2aStorageError, InMemoryA2aStorage};
use turul_a2a::streaming::TaskEventBroker;
use turul_a2a_types::{Message, Task, TaskState};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Records executor invocations + the claims observed on each call.
struct ClaimsObservingExecutor {
    invocations: Arc<AtomicUsize>,
    last_claims: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
}

impl ClaimsObservingExecutor {
    fn new() -> (
        Arc<Self>,
        Arc<AtomicUsize>,
        Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    ) {
        let invocations = Arc::new(AtomicUsize::new(0));
        let last_claims = Arc::new(tokio::sync::Mutex::new(None));
        let ex = Arc::new(Self {
            invocations: invocations.clone(),
            last_claims: last_claims.clone(),
        });
        (ex, invocations, last_claims)
    }
}

#[async_trait]
impl AgentExecutor for ClaimsObservingExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _msg: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        *self.last_claims.lock().await = ctx.claims.clone();
        let mut proto = task.as_proto().clone();
        proto.status = Some(turul_a2a_proto::TaskStatus {
            state: turul_a2a_proto::TaskState::Completed.into(),
            message: None,
            timestamp: None,
        });
        *task = Task::try_from(proto).unwrap();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a::card_builder::AgentCardBuilder::new("Durable executor test", "1.0.0")
            .description("Durable executor queue test harness")
            .url("http://localhost", "JSONRPC", "1.0")
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .build()
            .unwrap()
    }
}

/// Minimal no-op executor for tests that don't care about claims.
struct NoOpExecutor;

#[async_trait]
impl AgentExecutor for NoOpExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _msg: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let mut proto = task.as_proto().clone();
        proto.status = Some(turul_a2a_proto::TaskStatus {
            state: turul_a2a_proto::TaskState::Completed.into(),
            message: None,
            timestamp: None,
        });
        *task = Task::try_from(proto).unwrap();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a::card_builder::AgentCardBuilder::new("Durable executor test", "1.0.0")
            .description("Durable executor queue test harness")
            .url("http://localhost", "JSONRPC", "1.0")
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .build()
            .unwrap()
    }
}

/// Fake DurableExecutorQueue that captures enqueued jobs. `max_bytes`
/// controls the preflight ceiling. `fail_enqueue` toggles the
/// synthetic transport failure used by the compensation test.
struct FakeQueue {
    max_bytes: usize,
    fail_enqueue: bool,
    captured: Arc<tokio::sync::Mutex<Vec<QueuedExecutorJob>>>,
}

impl FakeQueue {
    fn new(max_bytes: usize) -> (Arc<Self>, Arc<tokio::sync::Mutex<Vec<QueuedExecutorJob>>>) {
        let captured = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let q = Arc::new(Self {
            max_bytes,
            fail_enqueue: false,
            captured: captured.clone(),
        });
        (q, captured)
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            max_bytes: 256 * 1024,
            fail_enqueue: true,
            captured: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        })
    }
}

#[async_trait]
impl DurableExecutorQueue for FakeQueue {
    fn max_payload_bytes(&self) -> usize {
        self.max_bytes
    }

    async fn enqueue(&self, job: QueuedExecutorJob) -> Result<(), QueueError> {
        if self.fail_enqueue {
            return Err(QueueError::Transport("simulated transport failure".into()));
        }
        self.captured.lock().await.push(job);
        Ok(())
    }

    fn kind(&self) -> &'static str {
        "fake"
    }
}

fn storage_with_push_dispatch() -> Arc<InMemoryA2aStorage> {
    Arc::new(InMemoryA2aStorage::new().with_push_dispatch_enabled(true))
}

fn base_state(executor: Arc<dyn AgentExecutor>) -> AppState {
    let s = storage_with_push_dispatch();
    AppState {
        executor,
        task_storage: s.clone(),
        push_storage: s.clone(),
        event_store: s.clone(),
        atomic_store: s.clone(),
        event_broker: TaskEventBroker::new(),
        middleware_stack: Arc::new(turul_a2a::middleware::MiddlewareStack::new(vec![])),
        runtime_config: RuntimeConfig::default(),
        in_flight: Arc::new(InFlightRegistry::new()),
        cancellation_supervisor: s,
        push_delivery_store: None,
        push_dispatcher: None,
        service: common::service(),
        durable_executor_queue: None,
    }
}

fn state_with_queue(
    executor: Arc<dyn AgentExecutor>,
    queue: Arc<dyn DurableExecutorQueue>,
) -> AppState {
    let mut state = base_state(executor);
    state.runtime_config.supports_return_immediately = true;
    state.durable_executor_queue = Some(queue);
    state
}

async fn json_response(
    router: turul_a2a::A2aHandler,
    req: Request<Body>,
) -> (u16, serde_json::Value) {
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let body = resp.into_body().collect(usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::json!({})),
    )
}

fn send_body(return_immediately: bool) -> String {
    serde_json::json!({
        "message": {
            "messageId": uuid::Uuid::now_v7().to_string(),
            "role": "ROLE_USER",
            "parts": [{"text": "hello", "mediaType": "text/plain"}],
        },
        "configuration": { "returnImmediately": return_immediately },
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Envelope round-trip
// ---------------------------------------------------------------------------

#[test]
fn queued_executor_job_envelope_roundtrip_preserves_claims() {
    let claims = serde_json::json!({
        "sub": "user-123",
        "iss": "https://auth.example.test",
        "exp": 1_900_000_000i64,
    });
    let mut job = QueuedExecutorJob::new(
        "tenant-a",
        "user-123",
        "task-x",
        "ctx-y",
        turul_a2a_proto::Message {
            message_id: "m1".into(),
            role: turul_a2a_proto::Role::User.into(),
            ..Default::default()
        },
        123_456_789,
    );
    job.claims = Some(claims.clone());
    let encoded = serde_json::to_string(&job).unwrap();
    let decoded: QueuedExecutorJob = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.version, QueuedExecutorJob::VERSION);
    assert_eq!(decoded.tenant, "tenant-a");
    assert_eq!(decoded.owner, "user-123");
    assert_eq!(decoded.task_id, "task-x");
    assert_eq!(decoded.context_id, "ctx-y");
    assert_eq!(decoded.claims, Some(claims));
    assert_eq!(decoded.enqueued_at_micros, 123_456_789);
}

/// The envelope's wire shape: one snake_case member per field, and an
/// envelope enqueued before `accepted_output_modes` / `request_metadata`
/// existed still decodes, with both empty.
#[test]
fn queued_executor_job_wire_shape_is_stable() {
    let job = QueuedExecutorJob::new(
        "t",
        "o",
        "task",
        "ctx",
        turul_a2a_proto::Message::default(),
        7,
    );
    let encoded = serde_json::to_value(&job).unwrap();
    let mut keys: Vec<&str> = encoded
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "accepted_output_modes",
            "activated_extensions",
            "claims",
            "context_id",
            "enqueued_at_micros",
            "message",
            "owner",
            "request_metadata",
            "task_id",
            "tenant",
            "version",
        ]
    );
    assert_eq!(encoded["version"], QueuedExecutorJob::VERSION);

    let older = serde_json::json!({
        "version": 1, "tenant": "t", "owner": "o", "task_id": "task",
        "context_id": "ctx", "message": {}, "claims": null, "enqueued_at_micros": 7,
    });
    let decoded: QueuedExecutorJob = serde_json::from_value(older).unwrap();
    assert!(decoded.accepted_output_modes.is_empty());
    assert_eq!(decoded.request_metadata, None);
}

// ---------------------------------------------------------------------------
// Oversize payload must not create a task
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn oversize_payload_rejected_before_task_creation() {
    // max_bytes = 100 — any realistic payload (which includes three
    // UUIDs + field names + JSON overhead) will exceed this.
    let (queue, captured) = FakeQueue::new(100);
    let (executor, invocations, _claims) = ClaimsObservingExecutor::new();
    let state = state_with_queue(executor, queue);
    let task_storage = state.task_storage.clone();
    let router = turul_a2a::A2aHandler::new(state);

    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body(true)))
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 400, "oversize payload must return HTTP 400");

    let page = task_storage
        .list_tasks(turul_a2a::storage::TaskFilter {
            tenant: Some(String::new()),
            owner: Some("anonymous".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        page.tasks.is_empty(),
        "oversize payload must leave zero tasks"
    );
    assert!(
        captured.lock().await.is_empty(),
        "fake queue must not have been called for enqueue"
    );
    assert_eq!(
        invocations.load(Ordering::SeqCst),
        0,
        "executor must not have run"
    );
}

// ---------------------------------------------------------------------------
// Enqueue success → task is Working, executor not invoked locally
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn successful_enqueue_returns_working_without_executor_spawn() {
    let (queue, captured) = FakeQueue::new(256 * 1024);
    let (executor, invocations, _claims) = ClaimsObservingExecutor::new();
    let state = state_with_queue(executor, queue);
    let router = turul_a2a::A2aHandler::new(state);

    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body(true)))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200, "enqueue path must return 200: {body}");

    let state_str = body
        .pointer("/task/status/state")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert_eq!(state_str, "TASK_STATE_WORKING");

    let jobs = captured.lock().await;
    assert_eq!(jobs.len(), 1, "exactly one job enqueued");
    assert_eq!(jobs[0].version, QueuedExecutorJob::VERSION);
    assert_eq!(jobs[0].owner, "anonymous");

    // Executor must NOT have run in-process on the HTTP path.
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// Enqueue-failure compensation → task FAILED with reason message
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn enqueue_failure_compensates_to_failed_with_reason() {
    let queue = FakeQueue::failing();
    let (executor, invocations, _claims) = ClaimsObservingExecutor::new();
    let state = state_with_queue(executor, queue);
    let task_storage = state.task_storage.clone();
    let in_flight = state.in_flight.clone();
    let router = turul_a2a::A2aHandler::new(state);

    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body(true)))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    let reason = format!(
        "durable executor enqueue failed: {}",
        QueueError::Transport("simulated transport failure".into())
    );
    let expected = A2aError::Internal(reason.clone());
    assert_eq!(status, expected.http_status(), "{body}");
    assert_eq!(body, expected.to_http_error_body());

    let page = task_storage
        .list_tasks(turul_a2a::storage::TaskFilter {
            tenant: Some(String::new()),
            owner: Some("anonymous".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.tasks.len(), 1, "exactly one (FAILED) task exists");
    let t = &page.tasks[0];
    let s = t.status().unwrap().state().unwrap();
    assert_eq!(s, TaskState::Failed);

    let status_msg = t
        .status()
        .unwrap()
        .as_proto()
        .message
        .clone()
        .expect("FAILED status must carry reason Message");
    let text = status_msg
        .parts
        .iter()
        .filter_map(|p| match &p.content {
            Some(turul_a2a_proto::part::Content::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(text, reason, "the FAILED status message carries the reason");

    assert_eq!(invocations.load(Ordering::SeqCst), 0);
    assert_eq!(in_flight.len(), 0, "no executor was registered");
}

// ---------------------------------------------------------------------------
// Create-persist failure → typed error, nothing enqueued
// ---------------------------------------------------------------------------

/// Atomic store whose task creation either fails, or succeeds and then
/// takes `slow` to say so. Every other write goes to the wrapped
/// in-memory store.
struct CreateStore {
    inner: Arc<InMemoryA2aStorage>,
    slow: Option<std::time::Duration>,
}

#[async_trait]
impl A2aAtomicStore for CreateStore {
    fn backend_name(&self) -> &'static str {
        "create-failing"
    }

    fn push_dispatch_enabled(&self) -> bool {
        self.inner.push_dispatch_enabled()
    }

    async fn create_task_with_events(
        &self,
        tenant: &str,
        owner: &str,
        task: Task,
        events: Vec<turul_a2a::streaming::StreamEvent>,
    ) -> Result<(Task, Vec<u64>), A2aStorageError> {
        let Some(slow) = self.slow else {
            return Err(A2aStorageError::DatabaseError(
                "simulated persist failure".into(),
            ));
        };
        let created = self
            .inner
            .create_task_with_events(tenant, owner, task, events)
            .await;
        tokio::time::sleep(slow).await;
        created
    }

    async fn update_task_status_with_events(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        new_status: turul_a2a_types::TaskStatus,
        events: Vec<turul_a2a::streaming::StreamEvent>,
    ) -> Result<(Task, Vec<u64>), A2aStorageError> {
        self.inner
            .update_task_status_with_events(tenant, task_id, owner, new_status, events)
            .await
    }

    async fn update_task_with_events(
        &self,
        tenant: &str,
        owner: &str,
        task: Task,
        events: Vec<turul_a2a::streaming::StreamEvent>,
    ) -> Result<Vec<u64>, A2aStorageError> {
        self.inner
            .update_task_with_events(tenant, owner, task, events)
            .await
    }
}

/// The task is persisted before the job is enqueued and before the
/// accepting response: when the persist fails, the send returns the
/// typed storage error, nothing is enqueued, and no task exists.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn create_persist_failure_returns_error_and_enqueues_nothing() {
    let (queue, captured) = FakeQueue::new(256 * 1024);
    let (executor, invocations, _claims) = ClaimsObservingExecutor::new();
    let mut state = state_with_queue(executor, queue);
    let s = storage_with_push_dispatch();
    state.task_storage = s.clone();
    state.atomic_store = Arc::new(CreateStore {
        inner: s.clone(),
        slow: None,
    });
    let task_storage = state.task_storage.clone();
    let in_flight = state.in_flight.clone();
    let router = turul_a2a::A2aHandler::new(state);

    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body(true)))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    let expected = A2aError::from(A2aStorageError::DatabaseError(
        "simulated persist failure".into(),
    ));
    assert_eq!(status, expected.http_status(), "{body}");
    assert_eq!(body, expected.to_http_error_body());

    assert!(captured.lock().await.is_empty(), "nothing was enqueued");
    let page = task_storage
        .list_tasks(turul_a2a::storage::TaskFilter {
            tenant: Some(String::new()),
            owner: Some("anonymous".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(page.tasks.is_empty(), "no task was persisted");
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
    assert_eq!(in_flight.len(), 0, "no executor was registered");
}

/// A host drops the handler's future when its client goes away. A send
/// that has begun writing still finishes: here, its job is queued.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn a_send_dropped_after_its_first_write_is_still_queued() {
    let (queue, captured) = FakeQueue::new(256 * 1024);
    let (executor, _invocations, _claims) = ClaimsObservingExecutor::new();
    let mut state = state_with_queue(executor, queue);
    let s = storage_with_push_dispatch();
    state.task_storage = s.clone();
    state.atomic_store = Arc::new(CreateStore {
        inner: s.clone(),
        slow: Some(std::time::Duration::from_secs(5)),
    });
    let router = turul_a2a::A2aHandler::new(state);

    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body(true)))
        .unwrap();
    let gone = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        json_response(router.clone(), req),
    )
    .await;
    assert!(gone.is_err(), "the write is still in progress");
    assert!(captured.lock().await.is_empty());

    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    assert_eq!(captured.lock().await.len(), 1, "the job was queued");
}

// ---------------------------------------------------------------------------
// Executor validation refuses before task creation and enqueue
// ---------------------------------------------------------------------------

/// Refuses every message in `validate_message`.
struct RefusingExecutor;

#[async_trait]
impl AgentExecutor for RefusingExecutor {
    async fn validate_message(
        &self,
        _message: &Message,
        _ctx: &turul_a2a::executor::ValidationContext<'_>,
    ) -> Result<(), A2aError> {
        Err(A2aError::InvalidRequest {
            message: "field `x`: invalid".into(),
        })
    }

    async fn execute(
        &self,
        _task: &mut Task,
        _msg: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        panic!("a refused message must not reach execute");
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        NoOpExecutor.agent_card()
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn validation_refusal_creates_no_task_and_enqueues_nothing() {
    let (queue, captured) = FakeQueue::new(256 * 1024);
    let state = state_with_queue(Arc::new(RefusingExecutor), queue);
    let task_storage = state.task_storage.clone();
    let router = turul_a2a::A2aHandler::new(state);

    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body(true)))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    let expected = A2aError::InvalidRequest {
        message: "field `x`: invalid".into(),
    };
    assert_eq!(status, 400, "{body}");
    assert_eq!(body, expected.to_http_error_body());

    assert!(captured.lock().await.is_empty(), "nothing was enqueued");
    let page = task_storage
        .list_tasks(turul_a2a::storage::TaskFilter {
            tenant: Some(String::new()),
            owner: Some("anonymous".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(page.tasks.is_empty(), "no task was created");
}

// ---------------------------------------------------------------------------
// Claims plumbing — executor sees Some(claims) on blocking send
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn blocking_send_delivers_claims_to_executor() {
    // Use `core_send_message` directly so we can pass claims explicitly
    // (the HTTP path would require a live auth middleware + JWT, which
    // is overkill for this assertion).
    let (executor, invocations, last_claims) = ClaimsObservingExecutor::new();
    let state = base_state(executor);
    let claims_in = Some(serde_json::json!({"sub": "alice", "scope": "read"}));
    let _json = turul_a2a::router::core_send_message(
        state,
        "",
        "alice",
        claims_in.clone(),
        &Default::default(),
        serde_json::json!({
            "message": {
                "messageId": uuid::Uuid::now_v7().to_string(),
                "role": "ROLE_USER",
                "parts": [{"text": "hi", "mediaType": "text/plain"}],
            }
        })
        .to_string(),
    )
    .await
    .expect("send should succeed");
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert_eq!(*last_claims.lock().await, claims_in);
}

// ---------------------------------------------------------------------------
// Pending-dispatch marker skipped without push configs
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn pending_dispatch_skipped_when_no_push_configs() {
    let s = Arc::new(InMemoryA2aStorage::new().with_push_dispatch_enabled(true));
    let state = AppState {
        executor: Arc::new(NoOpExecutor),
        task_storage: s.clone(),
        push_storage: s.clone(),
        event_store: s.clone(),
        atomic_store: s.clone(),
        event_broker: TaskEventBroker::new(),
        middleware_stack: Arc::new(turul_a2a::middleware::MiddlewareStack::new(vec![])),
        runtime_config: RuntimeConfig::default(),
        in_flight: Arc::new(InFlightRegistry::new()),
        cancellation_supervisor: s.clone(),
        push_delivery_store: None,
        push_dispatcher: None,
        service: common::service(),
        durable_executor_queue: None,
    };
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body(false)))
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 200);

    // No push configs were registered → no pending-dispatch rows.
    use turul_a2a::push::A2aPushDeliveryStore;
    let stale = s
        .list_stale_pending_dispatches(
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            100,
        )
        .await
        .expect("list_stale works");
    assert!(
        stale.is_empty(),
        "framework must skip pending-dispatch writes when no push configs exist; got {} rows",
        stale.len()
    );
}

// ---------------------------------------------------------------------------
// Payload-survival regression (reviewer pin):
//
// Prove that the original message text, task_id, and context_id
// survive the HTTP enqueue -> dequeue -> executor hop intact. Without
// this test the example executors can claim payload survival but the
// framework has no pinned assertion — a silent regression could break
// adopters relying on correlation keys arriving at the executor.
//
// Flow: core_send_message with return_immediately=true + a
// capturing fake queue + a Message.metadata with two keys. Pull the
// captured QueuedExecutorJob. Build a SpawnScope from its fields and
// call run_queued_executor_job directly — the SQS Lambda handler
// does this same thing under the hood on dequeue. Read the terminal
// task and assert: text verbatim, task_id preserved, context_id
// preserved, metadata keys observable (keys only, never values).
// ---------------------------------------------------------------------------

/// Echoing executor for the payload-survival test: same behaviour as
/// the example executors (text + ids + metadata keys into a single
/// text artifact), but lives inside the framework test suite so the
/// assertion is independent of example code.
struct EchoingExecutor;

#[async_trait]
impl AgentExecutor for EchoingExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        msg: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let text = msg.joined_text();
        let keys = msg.metadata_keys();
        let context_id = ctx.context_id.as_deref().unwrap_or("");
        let body = format!(
            "echoed | text={text} | task_id={task_id} | context_id={context_id} | metadata_keys=[{keys}]",
            task_id = ctx.task_id,
            keys = keys.join(","),
        );
        task.append_artifact(turul_a2a_types::Artifact::new(
            "echo",
            vec![turul_a2a_types::Part::text(body)],
        ));
        let mut proto = task.as_proto().clone();
        proto.status = Some(turul_a2a_proto::TaskStatus {
            state: turul_a2a_proto::TaskState::Completed.into(),
            message: None,
            timestamp: None,
        });
        *task = Task::try_from(proto).unwrap();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a::card_builder::AgentCardBuilder::new("echo", "1.0.0")
            .description("payload-survival echoing test executor")
            .url("http://localhost", "JSONRPC", "1.0")
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .build()
            .unwrap()
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn durable_path_preserves_text_task_id_and_context_id_across_enqueue_dequeue() {
    // Distinctive probe text — if a regression drops the text somewhere
    // between HTTP enqueue and executor, this specific string goes
    // missing in the artifact assertion.
    const PROBE_TEXT: &str = "payload-survival-probe-4242";

    let (queue, captured) = FakeQueue::new(256 * 1024);
    let executor: Arc<dyn AgentExecutor> = Arc::new(EchoingExecutor);
    let state = state_with_queue(executor, queue);
    let task_storage = state.task_storage.clone();

    // HTTP enqueue path with return_immediately=true + a Message.metadata
    // containing two correlation keys. Values are distinctive enough
    // that a leak would be visible.
    let body = serde_json::json!({
        "message": {
            "messageId": "probe-1",
            "role": "ROLE_USER",
            "parts": [{"text": PROBE_TEXT, "mediaType": "text/plain"}],
            "metadata": {
                "trigger_id": "trig-4242",
                "attempt": 1,
            }
        },
        "configuration": {"returnImmediately": true},
    })
    .to_string();
    let response = turul_a2a::router::core_send_message(
        state.clone(),
        "",
        "anonymous",
        None,
        &Default::default(),
        body,
    )
    .await
    .expect("send");
    let response_json = response;
    let task_id_from_http = response_json
        .pointer("/task/id")
        .and_then(|v| v.as_str())
        .expect("task.id in response")
        .to_string();
    let context_id_from_http = response_json
        .pointer("/task/contextId")
        .and_then(|v| v.as_str())
        .expect("task.contextId in response")
        .to_string();

    // Pull the captured envelope. This IS what SQS would carry on a
    // real deployment.
    let jobs = captured.lock().await;
    assert_eq!(jobs.len(), 1, "exactly one job enqueued");
    let job = jobs[0].clone();
    drop(jobs);

    // Envelope-level assertions (wire-shape of what crosses SQS).
    assert_eq!(job.version, QueuedExecutorJob::VERSION);
    assert_eq!(
        job.task_id, task_id_from_http,
        "enqueued task_id matches HTTP response"
    );
    assert_eq!(job.context_id, context_id_from_http);
    assert_eq!(job.tenant, "");
    assert_eq!(job.owner, "anonymous");
    let enqueued_text = job
        .message
        .parts
        .iter()
        .filter_map(|p| match &p.content {
            Some(turul_a2a_proto::part::Content::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(enqueued_text, PROBE_TEXT, "text survived HTTP -> envelope");

    // Dequeue path: build SpawnScope from the envelope, call
    // run_queued_executor_job directly — same function the Lambda SQS
    // handler invokes per record.
    use turul_a2a::server::spawn::{SpawnDeps, SpawnScope, run_queued_executor_job};
    let deps = SpawnDeps {
        executor: state.executor.clone(),
        task_storage: state.task_storage.clone(),
        atomic_store: state.atomic_store.clone(),
        event_broker: state.event_broker.clone(),
        in_flight: state.in_flight.clone(),
        push_dispatcher: state.push_dispatcher.clone(),
        service: common::service(),
    };
    let scope = SpawnScope::from_queued_job(&job).expect("message round-trips");
    run_queued_executor_job(deps, scope).await;

    // Read the terminal task. Artifact must contain the exact probe
    // text + task_id + context_id + metadata KEYS (not values).
    let task = task_storage
        .get_task("", &task_id_from_http, "anonymous", None)
        .await
        .expect("get_task")
        .expect("task exists");
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::Completed,
        "terminal state is Completed after dequeue-side executor run"
    );

    let artifact = &task.artifacts()[0];
    let artifact_text = artifact
        .parts
        .iter()
        .filter_map(|p| match &p.content {
            Some(turul_a2a_proto::part::Content::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect::<String>();

    // Positive assertions: the three ids + text all survived.
    assert!(
        artifact_text.contains(PROBE_TEXT),
        "artifact must contain probe text verbatim; got {artifact_text:?}"
    );
    assert!(
        artifact_text.contains(&task_id_from_http),
        "artifact must contain the task_id HTTP returned; got {artifact_text:?}"
    );
    assert!(
        artifact_text.contains(&context_id_from_http),
        "artifact must contain context_id; got {artifact_text:?}"
    );
    assert!(
        artifact_text.contains("trigger_id") && artifact_text.contains("attempt"),
        "artifact must mention metadata keys; got {artifact_text:?}"
    );

    // Negative assertions: metadata VALUES are NOT surfaced in the
    // artifact or log (the demo guardrail — keys only, no values).
    assert!(
        !artifact_text.contains("trig-4242"),
        "artifact must NOT contain metadata VALUE 'trig-4242' (keys-only guardrail); got {artifact_text:?}"
    );
}
