//! JSON-RPC dispatch integration tests.
//!
//! Reuses the same core handler logic as HTTP routes.
//! Tests verify exact method names, response envelopes, and error mappings.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::Oneshot as _;
use http::Request;
use turul_http::Body;

use turul_a2a::error::A2aError;
use turul_a2a::executor::AgentExecutor;
use turul_a2a::router::AppState;
use turul_a2a::storage::InMemoryA2aStorage;
use turul_a2a_types::{Message, Task};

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
        *task = Task::try_from(proto).unwrap();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "Test Agent".into(),
            description: "A test agent".into(),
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
                push_notifications: Some(true),
                extensions: vec![],
                extended_agent_card: Some(true),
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

fn jsonrpc_request(method: &str, params: serde_json::Value, id: i64) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
        "id": id,
    })
    .to_string()
}

async fn jsonrpc_call(router: turul_a2a::A2aHandler, body: &str) -> (u16, serde_json::Value) {
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect(usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or_default();
    (status, json)
}

// =========================================================
// JSON-RPC framework errors
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn invalid_json_returns_parse_error() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let (_, body) = jsonrpc_call(router, "not valid json{{{").await;
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["error"]["code"], -32700);
    assert!(body["id"].is_null());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn missing_jsonrpc_field_returns_invalid_request() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = serde_json::json!({"method": "GetTask", "id": 1}).to_string();
    let (_, body) = jsonrpc_call(router, &req).await;
    assert_eq!(body["error"]["code"], -32600);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn wrong_jsonrpc_version_returns_invalid_request() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = serde_json::json!({"jsonrpc": "1.0", "method": "GetTask", "id": 1}).to_string();
    let (_, body) = jsonrpc_call(router, &req).await;
    assert_eq!(body["error"]["code"], -32600);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn missing_method_returns_invalid_request() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = serde_json::json!({"jsonrpc": "2.0", "id": 1}).to_string();
    let (_, body) = jsonrpc_call(router, &req).await;
    assert_eq!(body["error"]["code"], -32600);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn unknown_method_returns_method_not_found() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = jsonrpc_request("NonExistentMethod", serde_json::json!({}), 1);
    let (_, body) = jsonrpc_call(router, &req).await;
    assert_eq!(body["error"]["code"], -32601);
    assert_eq!(body["id"], 1);
}

// =========================================================
// SendMessage via JSON-RPC — exact method name, response shape
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn send_message_returns_send_message_response() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let params = serde_json::json!({
        "message": {
            "messageId": "jrpc-m1",
            "role": "ROLE_USER",
            "parts": [{"text": "hello via jsonrpc"}]
        }
    });
    let req = jsonrpc_request("SendMessage", params, 10);
    let (status, body) = jsonrpc_call(router, &req).await;

    assert_eq!(status, 200);
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 10);
    assert!(body.get("error").is_none(), "should not have error");

    // Result is SendMessageResponse — must have task or message
    let result = &body["result"];
    assert!(
        result.get("task").is_some() || result.get("message").is_some(),
        "SendMessageResponse must have task or message, got: {result}"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn send_message_with_tenant_in_params() {
    let state = test_state();
    let params = serde_json::json!({
        "tenant": "acme",
        "message": {
            "messageId": "jrpc-mt",
            "role": "ROLE_USER",
            "parts": [{"text": "tenant message"}]
        }
    });
    let req = jsonrpc_request("SendMessage", params, 11);
    let (_, body) = jsonrpc_call(turul_a2a::A2aHandler::new(state.clone()), &req).await;
    assert!(body.get("error").is_none(), "{body}");
    let task_id = body["result"]["task"]["id"]
        .as_str()
        .expect("task id")
        .to_string();

    // Readback proves the task was scoped to tenant "acme": visible with
    // params.tenant = "acme", invisible from the default tenant and from
    // another tenant.
    let get = |tenant: Option<&str>| {
        let mut params = serde_json::json!({"id": task_id});
        if let Some(t) = tenant {
            params["tenant"] = serde_json::json!(t);
        }
        jsonrpc_request("GetTask", params, 12)
    };
    let (_, body) = jsonrpc_call(
        turul_a2a::A2aHandler::new(state.clone()),
        &get(Some("acme")),
    )
    .await;
    assert_eq!(body["result"]["id"], task_id.as_str(), "{body}");

    for other in [None, Some("other-tenant")] {
        let (_, body) = jsonrpc_call(turul_a2a::A2aHandler::new(state.clone()), &get(other)).await;
        assert_eq!(body["error"]["code"], -32001, "tenant {other:?}: {body}");
    }

    // The HTTP tenant route sees the same scoping.
    let req = Request::get(format!("/acme/tasks/{task_id}"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let resp = turul_a2a::A2aHandler::new(state)
        .oneshot(req)
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

// =========================================================
// GetTask via JSON-RPC
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_via_jsonrpc() {
    let state = test_state();

    // Create task via SendMessage
    let router = turul_a2a::A2aHandler::new(state.clone());
    let params = serde_json::json!({
        "message": {
            "messageId": "jrpc-gt",
            "role": "ROLE_USER",
            "parts": [{"text": "create for get"}]
        }
    });
    let (_, send_body) = jsonrpc_call(router, &jsonrpc_request("SendMessage", params, 1)).await;
    let task_id = send_body["result"]["task"]["id"].as_str().unwrap();

    // GetTask
    let router = turul_a2a::A2aHandler::new(state);
    let params = serde_json::json!({"id": task_id});
    let (_, body) = jsonrpc_call(router, &jsonrpc_request("GetTask", params, 2)).await;
    assert_eq!(body["id"], 2);
    assert!(body.get("error").is_none());
    assert_eq!(body["result"]["id"].as_str().unwrap(), task_id);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_not_found_returns_a2a_error_with_error_info() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let params = serde_json::json!({"id": "nonexistent"});
    let (_, body) = jsonrpc_call(router, &jsonrpc_request("GetTask", params, 3)).await;

    assert_eq!(body["error"]["code"], -32001); // JSONRPC_TASK_NOT_FOUND
    // Must have ErrorInfo as the typed entry in the data array
    let details = body["error"]["data"].as_array().expect("data is an array");
    assert_eq!(details.len(), 1);
    let data = &details[0];
    assert_eq!(data["@type"], "type.googleapis.com/google.rpc.ErrorInfo");
    assert_eq!(data["reason"], "TASK_NOT_FOUND");
    assert_eq!(data["domain"], "a2a-protocol.org");
}

// =========================================================
// ListTasks via JSON-RPC
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn list_tasks_via_jsonrpc() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let params = serde_json::json!({});
    let (_, body) = jsonrpc_call(router, &jsonrpc_request("ListTasks", params, 4)).await;

    assert!(body.get("error").is_none());
    let result = &body["result"];
    assert!(result.get("tasks").is_some());
    assert!(result.get("nextPageToken").is_some());
    assert!(result.get("pageSize").is_some());
    assert!(result.get("totalSize").is_some());
}

// =========================================================
// CancelTask via JSON-RPC — TaskNotCancelable maps to -32002
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn cancel_completed_task_returns_not_cancelable_error() {
    let state = test_state();

    // Create and complete task
    let router = turul_a2a::A2aHandler::new(state.clone());
    let params = serde_json::json!({
        "message": {
            "messageId": "jrpc-ct",
            "role": "ROLE_USER",
            "parts": [{"text": "cancel me"}]
        }
    });
    let (_, send_body) = jsonrpc_call(router, &jsonrpc_request("SendMessage", params, 1)).await;
    let task_id = send_body["result"]["task"]["id"].as_str().unwrap();

    // Cancel completed task
    let router = turul_a2a::A2aHandler::new(state);
    let params = serde_json::json!({"id": task_id});
    let (_, body) = jsonrpc_call(router, &jsonrpc_request("CancelTask", params, 5)).await;

    assert_eq!(body["error"]["code"], -32002); // JSONRPC_TASK_NOT_CANCELABLE
    let data = &body["error"]["data"][0];
    assert_eq!(data["reason"], "TASK_NOT_CANCELABLE");
    assert_eq!(data["domain"], "a2a-protocol.org");
}

// =========================================================
// GetExtendedAgentCard via JSON-RPC
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_extended_agent_card_not_configured() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let params = serde_json::json!({});
    let (_, body) = jsonrpc_call(router, &jsonrpc_request("GetExtendedAgentCard", params, 6)).await;

    assert_eq!(body["error"]["code"], -32007); // EXTENDED_AGENT_CARD_NOT_CONFIGURED
    let data = &body["error"]["data"][0];
    assert_eq!(data["reason"], "EXTENDED_AGENT_CARD_NOT_CONFIGURED");
}

// =========================================================
// JSON-RPC response preserves request id
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn response_preserves_request_id() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = jsonrpc_request("ListTasks", serde_json::json!({}), 42);
    let (_, body) = jsonrpc_call(router, &req).await;
    assert_eq!(body["id"], 42);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn string_id_preserved() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "ListTasks",
        "params": {},
        "id": "string-id-123"
    })
    .to_string();
    let (_, body) = jsonrpc_call(router, &req).await;
    assert_eq!(body["id"], "string-id-123");
}

// =========================================================
// Notifications (no id) must not receive a response
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn notification_without_id_returns_empty_body() {
    let router = turul_a2a::A2aHandler::new(test_state());
    // JSON-RPC 2.0: request without "id" is a notification — server must not reply
    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "ListTasks",
        "params": {}
    })
    .to_string();
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(req_body))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect(usize::MAX).await.unwrap();

    assert_eq!(status, 204, "notification gets 204 No Content");
    assert!(
        bytes.is_empty(),
        "Notification must not produce a response body, got {}",
        String::from_utf8_lossy(&bytes)
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn notification_error_still_suppressed() {
    let router = turul_a2a::A2aHandler::new(test_state());
    // Notification that would produce an error — still must not reply
    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "NonExistentMethod",
        "params": {}
    })
    .to_string();
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(req_body))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect(usize::MAX).await.unwrap();

    assert_eq!(status, 204, "notification gets 204 No Content");
    assert!(
        bytes.is_empty(),
        "Notification error must not produce a response body"
    );
}

// =========================================================
// Non-object params must be rejected as invalid params
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn array_params_returns_invalid_params() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "ListTasks",
        "params": [1, 2, 3],
        "id": 99
    })
    .to_string();
    let (_, body) = jsonrpc_call(router, &req_body).await;
    assert_eq!(
        body["error"]["code"], -32602,
        "Array params should be -32602 Invalid params"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scalar_params_returns_invalid_params() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "ListTasks",
        "params": "not an object",
        "id": 100
    })
    .to_string();
    let (_, body) = jsonrpc_call(router, &req_body).await;
    assert_eq!(
        body["error"]["code"], -32602,
        "Scalar params should be -32602 Invalid params"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn null_params_treated_as_empty_object() {
    let router = turul_a2a::A2aHandler::new(test_state());
    // null params should be treated as {} (no params), not rejected
    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "ListTasks",
        "params": null,
        "id": 101
    })
    .to_string();
    let (_, body) = jsonrpc_call(router, &req_body).await;
    assert!(
        body.get("error").is_none(),
        "null params should be accepted as empty"
    );
}

// =========================================================
// JSON-RPC Streaming Tests
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_send_streaming_message_returns_sse_with_envelopes() {
    let state = test_state();
    // Kept alive for the stream's lifetime, so its end is the server's
    // decision.
    let router = turul_a2a::A2aHandler::new(state);

    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "SendStreamingMessage",
        "params": {
            "message": {
                "messageId": "jrpc-stream-1",
                "role": "ROLE_USER",
                "parts": [{"text": "stream test"}]
            }
        },
        "id": 99
    })
    .to_string();

    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .header("a2a-version", "1.0")
        .body(Body::from(req_body))
        .unwrap();

    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "JSON-RPC streaming should return text/event-stream, got: {content_type}"
    );

    let events = common::read_sse(resp.into_body(), std::time::Duration::from_secs(5))
        .await
        .closed();
    assert!(
        events[0]["result"].get("task").is_some(),
        "the first event is the Task snapshot, got {events:?}"
    );

    // Every event should be a JSON-RPC envelope with the original request id
    for (i, event) in events.iter().enumerate() {
        assert_eq!(
            event["jsonrpc"], "2.0",
            "Event {i} should have jsonrpc field"
        );
        assert_eq!(
            event["id"], 99,
            "Event {i} should carry original request id"
        );
        assert!(
            event.get("result").is_some(),
            "Event {i} should have result field"
        );
    }

    // The stream ends with the terminal COMPLETED event.
    let states: Vec<&str> = events
        .iter()
        .filter_map(|e| e["result"]["statusUpdate"]["status"]["state"].as_str())
        .collect();
    assert_eq!(states, ["TASK_STATE_COMPLETED"]);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_subscribe_to_task_returns_task_snapshot_first() {
    let state = test_state();

    // Create a non-terminal task with events via atomic store
    let task = turul_a2a_types::Task::new(
        "jrpc-sub-1",
        turul_a2a_types::TaskStatus::new(turul_a2a_types::TaskState::Submitted),
    )
    .with_context_id("ctx-jrpc-sub");

    let submitted_event = turul_a2a::streaming::StreamEvent::StatusUpdate {
        status_update: turul_a2a::streaming::StatusUpdatePayload {
            task_id: "jrpc-sub-1".to_string(),
            context_id: "ctx-jrpc-sub".to_string(),
            status: serde_json::json!({"state": "TASK_STATE_SUBMITTED"}),
        },
    };

    state
        .atomic_store
        .create_task_with_events("", "anonymous", task, vec![submitted_event])
        .await
        .unwrap();

    let working_event = turul_a2a::streaming::StreamEvent::StatusUpdate {
        status_update: turul_a2a::streaming::StatusUpdatePayload {
            task_id: "jrpc-sub-1".to_string(),
            context_id: "ctx-jrpc-sub".to_string(),
            status: serde_json::json!({"state": "TASK_STATE_WORKING"}),
        },
    };

    state
        .atomic_store
        .update_task_status_with_events(
            "",
            "jrpc-sub-1",
            "anonymous",
            turul_a2a_types::TaskStatus::new(turul_a2a_types::TaskState::Working),
            vec![working_event],
        )
        .await
        .unwrap();

    // Subscribe via JSON-RPC; the router (and so the server state)
    // stays alive for the stream's lifetime.
    let router = turul_a2a::A2aHandler::new(state);
    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "SubscribeToTask",
        "params": {"id": "jrpc-sub-1"},
        "id": 77
    })
    .to_string();

    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .header("a2a-version", "1.0")
        .body(Body::from(req_body))
        .unwrap();

    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);

    // The snapshot already reflects the stored SUBMITTED and WORKING
    // events, so neither is replayed after it; the task stays WORKING,
    // so the stream stays open.
    let events = common::read_sse(resp.into_body(), std::time::Duration::from_secs(1))
        .await
        .still_open();
    assert_eq!(events.len(), 1, "snapshot only, got {events:?}");

    // First event should be Task snapshot in JSON-RPC envelope
    let first = &events[0];
    assert_eq!(first["jsonrpc"], "2.0");
    assert_eq!(first["id"], 77);
    assert!(
        first["result"].get("task").is_some(),
        "First event should be Task snapshot, got: {}",
        first["result"]
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_subscribe_terminal_task_returns_error() {
    let state = test_state();

    // Create and complete a task
    let task = turul_a2a_types::Task::new(
        "jrpc-term-1",
        turul_a2a_types::TaskStatus::new(turul_a2a_types::TaskState::Submitted),
    )
    .with_context_id("ctx-jrpc-term");

    state
        .atomic_store
        .create_task_with_events("", "anonymous", task, vec![])
        .await
        .unwrap();

    // Move to completed
    let mut task = state
        .task_storage
        .get_task("", "jrpc-term-1", "anonymous", None)
        .await
        .unwrap()
        .unwrap();
    task.set_status(turul_a2a_types::TaskStatus::new(
        turul_a2a_types::TaskState::Working,
    ));
    task.complete();
    state
        .atomic_store
        .update_task_with_events("", "anonymous", task, vec![])
        .await
        .unwrap();

    // Subscribe to terminal task via JSON-RPC
    let router = turul_a2a::A2aHandler::new(state);
    let req_body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "SubscribeToTask",
        "params": {"id": "jrpc-term-1"},
        "id": 88
    })
    .to_string();

    let (_, body) = jsonrpc_call(router, &req_body).await;

    // A JSON-RPC UnsupportedOperationError (spec §3.1.6, §5.4), not an
    // SSE stream.
    assert_eq!(body["id"], 88, "{body}");
    assert_eq!(body["error"]["code"], -32004, "{body}");
    assert_eq!(body["error"]["data"][0]["reason"], "UNSUPPORTED_OPERATION");
    assert_eq!(body["error"]["data"][0]["domain"], "a2a-protocol.org");
}

/// GetTask params are decoded with the proto3 JSON mapping: a historyLength
/// that does not fit int32 is an invalid request, not silently wrapped.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_history_length_out_of_int32_range_is_invalid_params() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let params = serde_json::json!({"id": "any", "historyLength": -4294967296_i64});
    let (_, body) = jsonrpc_call(router, &jsonrpc_request("GetTask", params, 9)).await;
    assert_eq!(body["error"]["code"], -32602, "{body}");
}
