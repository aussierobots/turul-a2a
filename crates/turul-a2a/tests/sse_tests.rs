//! SSE transport integration tests.
//!
//! Tests the actual HTTP response shape from /message:stream and /tasks/{id}:subscribe.
//! Reads the streamed body from tower::ServiceExt, not a full network client.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use common::Oneshot as _;
use http::Request;
use turul_http::Body;

use turul_a2a::error::A2aError;
use turul_a2a::executor::AgentExecutor;
use turul_a2a::router::AppState;
use turul_a2a::storage::{A2aEventStore, A2aStorageError, InMemoryA2aStorage};
use turul_a2a::streaming::StreamEvent;
use turul_a2a_types::{Message, Task};

/// Executor that completes the task and produces one artifact.
struct CompletingExecutor;

#[async_trait::async_trait]
impl AgentExecutor for CompletingExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _message: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), A2aError> {
        let mut proto = task.as_proto().clone();
        proto.status = Some(turul_a2a_proto::TaskStatus {
            state: turul_a2a_proto::TaskState::Completed.into(),
            message: None,
            timestamp: None,
        });
        proto.artifacts.push(turul_a2a_proto::Artifact {
            artifact_id: "art-sse".into(),
            name: "SSE Result".into(),
            description: String::new(),
            parts: vec![turul_a2a_proto::Part {
                content: Some(turul_a2a_proto::part::Content::Text(
                    "streamed result".into(),
                )),
                metadata: None,
                filename: String::new(),
                media_type: String::new(),
            }],
            metadata: None,
            extensions: vec![],
        });
        *task = Task::try_from(proto).unwrap();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "SSE Test Agent".into(),
            description: "Agent for SSE tests".into(),
            supported_interfaces: vec![turul_a2a_proto::AgentInterface {
                url: "http://localhost:3000".into(),
                protocol_binding: "JSONRPC".into(),
                tenant: String::new(),
                protocol_version: "1.0".into(),
            }],
            provider: None,
            version: "1.0.0".into(),
            documentation_url: None,
            capabilities: Some(turul_a2a_proto::AgentCapabilities {
                streaming: Some(true),
                push_notifications: Some(false),
                extensions: vec![],
                extended_agent_card: Some(false),
            }),
            security_schemes: HashMap::new(),
            security_requirements: vec![],
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: vec![],
            signatures: vec![],
            icon_url: None,
        }
    }
}

fn test_state() -> AppState {
    let s = InMemoryA2aStorage::new();
    AppState {
        executor: Arc::new(CompletingExecutor),
        task_storage: Arc::new(s.clone()),
        push_storage: Arc::new(s.clone()),
        event_store: std::sync::Arc::new(s.clone()),
        atomic_store: std::sync::Arc::new(s),
        event_broker: turul_a2a::streaming::TaskEventBroker::new(),
        middleware_stack: std::sync::Arc::new(turul_a2a::middleware::MiddlewareStack::new(vec![])),
        runtime_config: turul_a2a::server::RuntimeConfig::default(),
        in_flight: std::sync::Arc::new(turul_a2a::server::in_flight::InFlightRegistry::new()),
        cancellation_supervisor: std::sync::Arc::new(turul_a2a::storage::InMemoryA2aStorage::new()),
        push_delivery_store: None,
        push_dispatcher: None,
        service: common::service(),
        durable_executor_queue: None,
    }
}

fn send_message_body(id: &str, text: &str) -> String {
    serde_json::json!({
        "message": {
            "messageId": id,
            "role": "ROLE_USER",
            "parts": [{"text": text}]
        }
    })
    .to_string()
}

/// Stream `body` to a closing state. The caller keeps its router (and
/// so the server state) alive, so the end of the stream is the
/// server's decision, not a dropped broker.
async fn closed_stream(router: &turul_a2a::A2aHandler, body: &str) -> Vec<serde_json::Value> {
    let req = Request::post("/message:stream")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    common::read_sse(resp.into_body(), Duration::from_secs(5))
        .await
        .closed()
}

// =========================================================
// POST /message:stream — content type and event shape
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn message_stream_returns_text_event_stream() {
    let state = test_state();
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::post("/message:stream")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_body("sse-ct", "hello")))
        .unwrap();

    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "Expected text/event-stream, got: {content_type}"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn message_stream_first_event_is_task_snapshot() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let events = closed_stream(&router, &send_message_body("sse-first", "start")).await;

    // A2A §3.1.2: the stream MUST begin with the Task object.
    let first = &events[0];
    assert!(
        first.get("task").is_some(),
        "First event should be the Task snapshot, got: {first}"
    );
    let task = &first["task"];
    assert!(task.get("id").is_some());
    assert!(task.get("contextId").is_some());
    // The turn has started before the snapshot is taken.
    assert_eq!(task["status"]["state"], "TASK_STATE_WORKING");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn message_stream_events_are_proto_correct_stream_response() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let events = closed_stream(&router, &send_message_body("sse-shape", "check shape")).await;

    // Every event must be a valid StreamResponse variant: the Task
    // snapshot first, then status or artifact updates.
    assert!(events[0].get("task").is_some(), "first: {}", events[0]);
    for event in &events[1..] {
        let is_status = event.get("statusUpdate").is_some();
        let is_artifact = event.get("artifactUpdate").is_some();
        assert!(
            is_status || is_artifact,
            "Event must be statusUpdate or artifactUpdate, got: {event}"
        );
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn message_stream_closes_after_the_terminal_event() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let events = closed_stream(&router, &send_message_body("sse-term", "complete me")).await;

    // SUBMITTED and WORKING are reflected in the snapshot and not
    // replayed; COMPLETED is the only status update, it is the last
    // event, and the stream has closed after it.
    assert_eq!(common::status_states(&events), ["TASK_STATE_COMPLETED"]);
    assert!(
        events.last().unwrap().get("statusUpdate").is_some(),
        "the terminal status update is the last event, got {events:?}"
    );
}

// =========================================================
// POST /message:stream — tenant scoping
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn message_stream_tenant_prefixed_works() {
    let state = test_state();
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::post("/acme/message:stream")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_body("sse-tenant", "tenant stream")))
        .unwrap();

    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(content_type.contains("text/event-stream"));
}

// =========================================================
// GET /tasks/{id}:subscribe — existing task
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn subscribe_missing_task_returns_404() {
    let state = test_state();
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get("/tasks/nonexistent-task:subscribe")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();

    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 404);

    let body = resp.into_body().collect(usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let details = json["error"]["details"].as_array().unwrap();
    assert_eq!(details[0]["reason"], "TASK_NOT_FOUND");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn subscribe_terminal_task_returns_error() {
    // Spec §3.1.6: terminal tasks return UnsupportedOperationError
    let state = test_state();

    // Create and complete a task via normal send
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_body("sse-sub-term", "complete")))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let body = resp.into_body().collect(usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let task_id = json["task"]["id"].as_str().unwrap();

    // Subscribe to the completed task — should error
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get(format!("/tasks/{task_id}:subscribe"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        400,
        "Subscribe to terminal task should return 400 (UnsupportedOperationError)"
    );
    let body = resp.into_body().collect(usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["error"]["details"][0]["reason"],
        "UNSUPPORTED_OPERATION"
    );
    assert_eq!(json["error"]["details"][0]["domain"], "a2a-protocol.org");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn subscribe_tenant_scoped_missing_returns_404() {
    let state = test_state();

    // Create task under "acme"
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/acme/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_body("sse-sub-ts", "tenant task")))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let body = resp.into_body().collect(usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let task_id = json["task"]["id"].as_str().unwrap();

    // Subscribe under wrong tenant — should 404
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get(format!("/other/tasks/{task_id}:subscribe"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        404,
        "Subscribe under wrong tenant should 404"
    );
}

// =========================================================
// GET /tasks/{id}:subscribe — positive happy path
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn subscribe_non_terminal_task_returns_sse_opening_with_task_snapshot() {
    let state = test_state();

    // Create task with events via atomic store (D3 model)
    let task = turul_a2a_types::Task::new(
        "sub-happy-1",
        turul_a2a_types::TaskStatus::new(turul_a2a_types::TaskState::Submitted),
    )
    .with_context_id("ctx-sub-happy");

    let submitted_event = turul_a2a::streaming::StreamEvent::StatusUpdate {
        status_update: turul_a2a::streaming::StatusUpdatePayload {
            task_id: "sub-happy-1".to_string(),
            context_id: "ctx-sub-happy".to_string(),
            status: serde_json::json!({"state": "TASK_STATE_SUBMITTED"}),
        },
    };

    state
        .atomic_store
        .create_task_with_events("", "anonymous", task, vec![submitted_event])
        .await
        .unwrap();

    // Advance to Working with event
    let working_event = turul_a2a::streaming::StreamEvent::StatusUpdate {
        status_update: turul_a2a::streaming::StatusUpdatePayload {
            task_id: "sub-happy-1".to_string(),
            context_id: "ctx-sub-happy".to_string(),
            status: serde_json::json!({"state": "TASK_STATE_WORKING"}),
        },
    };

    state
        .atomic_store
        .update_task_status_with_events(
            "",
            "sub-happy-1",
            "anonymous",
            turul_a2a_types::TaskStatus::new(turul_a2a_types::TaskState::Working),
            vec![working_event],
        )
        .await
        .unwrap();

    // Subscribe — should return 200 + text/event-stream opening with
    // the snapshot. The router is kept alive so the server state is.
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get("/tasks/sub-happy-1:subscribe")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();

    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        200,
        "Subscribe to non-terminal task should return 200"
    );

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "Subscribe should return text/event-stream, got: {content_type}"
    );

    // Task snapshot only (spec §3.1.6): it already reflects the stored
    // SUBMITTED and WORKING events, so neither is replayed. The task
    // stays WORKING, so the stream stays open.
    let events = common::read_sse(resp.into_body(), Duration::from_secs(1))
        .await
        .still_open();
    assert_eq!(events.len(), 1, "snapshot only, got: {events:?}");

    // First event MUST be a Task object (spec §3.1.6)
    let first = &events[0];
    assert!(
        first.get("task").is_some(),
        "First subscribe event MUST be a Task object (spec §3.1.6), got: {first}"
    );
    assert_eq!(
        first["task"]["id"].as_str().unwrap_or(""),
        "sub-happy-1",
        "Task snapshot should contain the task ID"
    );
}

// =========================================================
// A storage error after the stream opened
// =========================================================

/// Event store whose reads fail once the stream is open: sequence
/// lookups and appends work, `get_events_after` does not.
struct FailingEventReads {
    inner: InMemoryA2aStorage,
}

#[async_trait::async_trait]
impl A2aEventStore for FailingEventReads {
    fn backend_name(&self) -> &'static str {
        "failing-event-reads"
    }

    async fn append_event(
        &self,
        tenant: &str,
        task_id: &str,
        event: StreamEvent,
    ) -> Result<u64, A2aStorageError> {
        self.inner.append_event(tenant, task_id, event).await
    }

    async fn get_events_after(
        &self,
        _tenant: &str,
        _task_id: &str,
        _after_sequence: u64,
    ) -> Result<Vec<(u64, StreamEvent)>, A2aStorageError> {
        Err(A2aStorageError::DatabaseError(
            "event store unavailable".into(),
        ))
    }

    async fn latest_sequence(&self, tenant: &str, task_id: &str) -> Result<u64, A2aStorageError> {
        self.inner.latest_sequence(tenant, task_id).await
    }

    async fn cleanup_expired(&self) -> Result<u64, A2aStorageError> {
        self.inner.cleanup_expired().await
    }
}

fn failing_reads_router() -> turul_a2a::A2aHandler {
    let mut state = test_state();
    let storage = InMemoryA2aStorage::new();
    state.task_storage = Arc::new(storage.clone());
    state.atomic_store = Arc::new(storage.clone());
    state.event_store = Arc::new(FailingEventReads { inner: storage });
    turul_a2a::A2aHandler::new(state)
}

/// The error the failing read surfaces as.
fn read_failure() -> A2aError {
    A2aStorageError::DatabaseError("event store unavailable".into()).into()
}

/// HTTP+SSE: after the snapshot, the stream carries one final frame with
/// the AIP-193 error object an HTTP error response would carry, then
/// closes — it does not end silently.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn http_stream_ends_with_error_frame_on_storage_failure() {
    let router = failing_reads_router();
    let frames = closed_stream(&router, &send_message_body("sse-err", "hello")).await;
    assert_eq!(frames.len(), 2, "snapshot, then the error: {frames:?}");
    assert!(frames[0].get("task").is_some(), "{frames:?}");
    assert_eq!(frames[1], read_failure().to_http_error_body());
    assert_eq!(frames[1]["error"]["code"], 500);
    assert_eq!(frames[1]["error"]["status"], "INTERNAL");
}

/// JSON-RPC: the final frame is a JSON-RPC error response carrying the
/// request id, then the stream closes.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_stream_ends_with_error_envelope_on_storage_failure() {
    let router = failing_reads_router();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "SendStreamingMessage",
        "params": serde_json::from_str::<serde_json::Value>(&send_message_body("rpc-err", "hi")).unwrap(),
    });
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let frames = common::read_sse(resp.into_body(), Duration::from_secs(5))
        .await
        .closed();
    assert_eq!(frames.len(), 2, "snapshot, then the error: {frames:?}");
    assert!(frames[0]["result"].get("task").is_some(), "{frames:?}");
    assert_eq!(
        frames[1],
        read_failure().to_jsonrpc_error(Some(&serde_json::json!(7)))
    );
    assert_eq!(frames[1]["error"]["code"], -32603);
    assert!(frames[1].get("result").is_none(), "{frames:?}");
}
