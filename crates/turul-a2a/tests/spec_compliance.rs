//! A2A v1.0 core-operation compliance walkthrough.
//!
//! This suite exercises every core RPC defined in the A2A v1.0
//! specification (normative proto source at
//! `crates/turul-a2a-proto/proto/a2a.proto`) on both transport
//! bindings the spec requires servers to expose:
//!
//! - **HTTP + JSON** — per-RPC `google.api.http` bindings.
//! - **JSON-RPC 2.0** — `POST /jsonrpc` with PascalCase method names.
//!
//! Per-RPC coverage matrix:
//!
//! | RPC                               | HTTP | JSON-RPC |
//! |-----------------------------------|------|----------|
//! | AgentCard (`/.well-known/...`)    |  ✅  |  n/a     |
//! | GetExtendedAgentCard              |  ✅  |  ✅      |
//! | SendMessage                       |  ✅  |  ✅      |
//! | SendStreamingMessage              |  ✅  |  see stream contract suite |
//! | GetTask                           |  ✅  |  ✅      |
//! | ListTasks                         |  ✅  |  ✅      |
//! | CancelTask                        |  ✅  |  ✅      |
//! | SubscribeToTask (terminal-400)    |  ✅  |  see stream contract suite |
//! | CreateTaskPushNotificationConfig  |  ✅  |  ✅      |
//! | GetTaskPushNotificationConfig     |  ✅  |  ✅      |
//! | ListTaskPushNotificationConfigs   |  ✅  |  ✅      |
//! | DeleteTaskPushNotificationConfig  |  ✅  |  ✅      |
//!
//! AgentCard discovery is HTTP-only by spec — there is no JSON-RPC
//! equivalent for the `.well-known` URL. Stream sequencing for
//! `SendStreamingMessage` + `SubscribeToTask` — first event is the Task,
//! close policy, send-target rules — runs on HTTP, JSON-RPC and gRPC
//! against one server in `stream_contract_tests.rs`; this file asserts
//! the streaming response shape and the "terminal-task subscribe returns
//! UnsupportedOperationError" contract (A2A spec §3.1.6).
//!
//! For each operation we assert:
//! - the wire path + verb match the proto's `google.api.http` option,
//! - the response envelope matches the spec (pbjson camelCase,
//!   required fields present, JSON-RPC responses preserve the
//!   request `id`),
//! - error paths carry the spec-mandated HTTP status and JSON-RPC
//!   code, plus a `google.rpc.ErrorInfo` under `error.details`
//!   (HTTP, AIP-193) or `error.data` (JSON-RPC 2.0) — spec §5.4,
//!   §9.5, §11.6.
//!
//! The tests stand up a single `A2aServer` handler
//! so the compliance harness is hermetic — no external ports, no
//! wiremock. Push-notification *delivery* wire mechanics are out of
//! scope here and are covered by `push_dispatcher_server_tests.rs`;
//! this file exercises the push *CRUD* surface.

mod common;

use std::collections::HashMap;

use async_trait::async_trait;
use common::Oneshot as _;
use http::{Method, Request};
use turul_http::Body;

use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::server::A2aServer;
use turul_a2a::storage::InMemoryA2aStorage;
use turul_a2a_types::{Message, Task};

// ---------------------------------------------------------------------------
// Compliance-agent harness
// ---------------------------------------------------------------------------

/// Minimal executor that completes any received task synchronously —
/// the equivalent of the A2A reference "echo" agent. Deterministic
/// enough to let the compliance suite assert wire shapes.
struct ComplianceAgent;

#[async_trait]
impl AgentExecutor for ComplianceAgent {
    async fn execute(
        &self,
        task: &mut Task,
        _msg: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let mut p = task.as_proto().clone();
        p.status = Some(turul_a2a_proto::TaskStatus {
            state: turul_a2a_proto::TaskState::Completed.into(),
            message: None,
            timestamp: None,
        });
        *task = Task::try_from(p).unwrap();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "turul-a2a compliance reference".into(),
            description: "A2A v1.0 compliance walkthrough agent".into(),
            supported_interfaces: vec![turul_a2a_proto::AgentInterface {
                url: "http://127.0.0.1:0".into(),
                protocol_binding: "HTTP+JSON".into(),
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

    fn extended_agent_card(
        &self,
        _claims: Option<&serde_json::Value>,
    ) -> Option<turul_a2a_proto::AgentCard> {
        // Extended card surfaces the same shape as the public card
        // but with a separate marker field so tests can distinguish.
        let mut card = self.agent_card();
        card.description = "turul-a2a compliance reference (extended)".into();
        Some(card)
    }
}

fn compliance_router() -> turul_a2a::A2aHandler {
    A2aServer::builder()
        .executor(ComplianceAgent)
        .storage(InMemoryA2aStorage::new())
        .build()
        .expect("server build")
        .handler()
}

fn http_send_body(message_id: &str, text: &str) -> String {
    serde_json::json!({
        "message": {
            "messageId": message_id,
            "role": "ROLE_USER",
            "parts": [{"text": text}],
        }
    })
    .to_string()
}

async fn http_call(
    router: turul_a2a::A2aHandler,
    method: Method,
    uri: &str,
    body: Option<String>,
) -> (u16, http::HeaderMap, serde_json::Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("A2A-Version", "1.0");
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let req = req
        .body(body.map(Body::from).unwrap_or_else(Body::empty))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect(usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, headers, json)
}

fn jsonrpc_body(method: &str, params: serde_json::Value, id: i64) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
        "id": id,
    })
    .to_string()
}

async fn jsonrpc_call(
    router: turul_a2a::A2aHandler,
    method: &str,
    params: serde_json::Value,
    id: i64,
) -> serde_json::Value {
    let (_, _, json) = http_call(
        router,
        Method::POST,
        "/jsonrpc",
        Some(jsonrpc_body(method, params, id)),
    )
    .await;
    json
}

/// Where a binding carries its error detail objects.
#[derive(Clone, Copy, Debug)]
enum ErrorSlot {
    /// HTTP+JSON (spec §11.6, AIP-193): `error.details`.
    HttpDetails,
    /// JSON-RPC 2.0 (spec §9.5): `error.data`.
    JsonRpcData,
}

/// A2A spec §5.4 / §9.5 / §11.6: every A2A error response carries a
/// `google.rpc.ErrorInfo` record with `reason` + `domain`, in the detail
/// array of the binding's own slot. Every detail object MUST carry
/// `@type`, and exactly one of them is the ErrorInfo.
fn assert_has_error_info(json: &serde_json::Value, slot: ErrorSlot, expected_reason: &str) {
    let error = json.get("error").expect("error envelope present");
    let (key, other) = match slot {
        ErrorSlot::HttpDetails => ("details", "data"),
        ErrorSlot::JsonRpcData => ("data", "details"),
    };
    assert!(
        error.get(other).is_none(),
        "{slot:?} error must not carry `{other}`; got {json}"
    );
    let details = error
        .get(key)
        .and_then(|d| d.as_array())
        .unwrap_or_else(|| panic!("{slot:?} error must carry a `{key}` array; got {json}"));
    for entry in details {
        assert!(
            entry.get("@type").and_then(|t| t.as_str()).is_some(),
            "every error detail object must carry `@type`; got {json}"
        );
    }
    let infos: Vec<&serde_json::Value> = details
        .iter()
        .filter(|entry| {
            entry.get("@type").and_then(|t| t.as_str())
                == Some("type.googleapis.com/google.rpc.ErrorInfo")
        })
        .collect();
    assert_eq!(
        infos.len(),
        1,
        "exactly one google.rpc.ErrorInfo in `{key}`; got {json}"
    );
    let info = infos[0];
    assert_eq!(
        info.get("reason").and_then(|v| v.as_str()),
        Some(expected_reason),
        "ErrorInfo.reason mismatch; full error: {json}"
    );
    assert_eq!(
        info.get("domain").and_then(|v| v.as_str()),
        Some("a2a-protocol.org"),
        "ErrorInfo.domain must be `a2a-protocol.org`"
    );
}

// ---------------------------------------------------------------------------
// Discovery: Agent Card (public) + Extended Agent Card (auth-gated)
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn public_agent_card_is_served_unauthenticated() {
    let router = compliance_router();
    let (status, _, card) =
        http_call(router, Method::GET, "/.well-known/agent-card.json", None).await;
    assert_eq!(status, 200);
    // Required fields per proto AgentCard.
    assert!(card.get("name").and_then(|v| v.as_str()).is_some());
    assert!(card.get("version").and_then(|v| v.as_str()).is_some());
    // pbjson camelCase: capabilities present even when partial.
    let caps = card
        .get("capabilities")
        .expect("capabilities field present (pbjson camelCase)");
    // `streaming` uses camelCase (field name is already one word).
    assert_eq!(caps.get("streaming"), Some(&serde_json::Value::Bool(true)));
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn extended_agent_card_returns_executor_supplied_card() {
    let router = compliance_router();
    let (status, _, card) = http_call(router, Method::GET, "/extendedAgentCard", None).await;
    assert_eq!(status, 200);
    // Our ComplianceAgent differentiates the extended card via the
    // description field; any shape change is a spec-compliance
    // regression.
    assert_eq!(
        card.get("description").and_then(|v| v.as_str()),
        Some("turul-a2a compliance reference (extended)")
    );
}

// ---------------------------------------------------------------------------
// SendMessage
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn send_message_http_returns_task_with_required_fields() {
    let router = compliance_router();
    let (status, _, resp) = http_call(
        router,
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-1", "hello")),
    )
    .await;
    assert_eq!(status, 200);
    // SendMessageResponse wraps a `task` or `message` per the proto.
    let task = resp
        .get("task")
        .expect("SendMessageResponse must carry `task` for task-producing agents");
    let id = task.get("id").and_then(|v| v.as_str()).expect("task.id");
    assert!(!id.is_empty());
    // status.state uses proto enum wire name.
    let state = task
        .get("status")
        .and_then(|s| s.get("state"))
        .and_then(|v| v.as_str())
        .expect("task.status.state");
    assert!(
        state.starts_with("TASK_STATE_"),
        "proto enum wire form required, got {state}"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn send_message_jsonrpc_returns_same_shape_as_http() {
    let router = compliance_router();
    let resp = jsonrpc_call(
        router,
        "SendMessage",
        serde_json::json!({
            "message": {
                "messageId": "m-compliance-2",
                "role": "ROLE_USER",
                "parts": [{"text": "hello"}],
            }
        }),
        7,
    )
    .await;
    assert_eq!(
        resp.get("jsonrpc").and_then(|v| v.as_str()),
        Some("2.0"),
        "JSON-RPC response must carry jsonrpc=\"2.0\""
    );
    assert_eq!(resp.get("id").and_then(|v| v.as_i64()), Some(7));
    let task = resp
        .get("result")
        .and_then(|r| r.get("task"))
        .expect("result.task present");
    assert!(task.get("id").and_then(|v| v.as_str()).is_some());
}

// ---------------------------------------------------------------------------
// GetTask
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_http_and_jsonrpc_both_return_the_same_task() {
    let router = compliance_router();

    // Create a task.
    let (_, _, send_resp) = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-get", "hi")),
    )
    .await;
    let task_id = send_resp
        .get("task")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .expect("task.id from send")
        .to_string();

    // HTTP GET.
    let (status, _, http_task) = http_call(
        router.clone(),
        Method::GET,
        &format!("/tasks/{task_id}"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        http_task.get("id").and_then(|v| v.as_str()),
        Some(task_id.as_str())
    );

    // JSON-RPC.
    let jrpc = jsonrpc_call(router, "GetTask", serde_json::json!({"id": task_id}), 42).await;
    let jrpc_task = jrpc.get("result").expect("result present");
    assert_eq!(
        jrpc_task.get("id").and_then(|v| v.as_str()),
        Some(task_id.as_str()),
        "JSON-RPC GetTask must return the same task as HTTP GetTask"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_not_found_maps_to_404_and_minus_32001() {
    let router = compliance_router();

    // HTTP.
    let (status, _, http_err) =
        http_call(router.clone(), Method::GET, "/tasks/does-not-exist", None).await;
    assert_eq!(status, 404, "TaskNotFoundError HTTP status");
    assert_has_error_info(&http_err, ErrorSlot::HttpDetails, "TASK_NOT_FOUND");

    // JSON-RPC.
    let jrpc = jsonrpc_call(
        router,
        "GetTask",
        serde_json::json!({"id": "does-not-exist"}),
        99,
    )
    .await;
    let code = jrpc
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(|v| v.as_i64())
        .expect("error.code");
    assert_eq!(
        code, -32001,
        "TaskNotFoundError JSON-RPC code per spec §5.4"
    );
    assert_has_error_info(&jrpc, ErrorSlot::JsonRpcData, "TASK_NOT_FOUND");
}

// ---------------------------------------------------------------------------
// ListTasks
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn list_tasks_http_carries_required_pagination_fields() {
    let router = compliance_router();
    let (_, _, sent) = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-list", "first")),
    )
    .await;
    let seeded_id = sent["task"]["id"].as_str().expect("seeded task id");

    let (status, _, page) = http_call(router, Method::GET, "/tasks", None).await;
    assert_eq!(status, 200);
    // ListTasksResponse REQUIRED fields per spec.
    let tasks = page["tasks"].as_array().expect("tasks array");
    assert_eq!(tasks.len(), 1, "exactly the seeded task: {page}");
    assert_eq!(tasks[0]["id"], seeded_id);
    assert_eq!(page["nextPageToken"], "", "single page has no next token");
    assert!(page.get("pageSize").and_then(|v| v.as_i64()).is_some());
    assert_eq!(page["totalSize"], 1);
}

// ---------------------------------------------------------------------------
// CancelTask
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn cancel_terminal_task_returns_400_and_task_not_cancelable_error() {
    let router = compliance_router();
    // ComplianceAgent drives tasks to COMPLETED synchronously, so
    // any task we create is immediately terminal — perfect for
    // exercising the TaskNotCancelableError path.
    let (_, _, send_resp) = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-cancel", "x")),
    )
    .await;
    let task_id = send_resp
        .get("task")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    // HTTP.
    let (status, _, http_err) = http_call(
        router.clone(),
        Method::POST,
        &format!("/tasks/{task_id}:cancel"),
        None,
    )
    .await;
    assert_eq!(status, 400, "TaskNotCancelableError HTTP status");
    assert_has_error_info(&http_err, ErrorSlot::HttpDetails, "TASK_NOT_CANCELABLE");

    // JSON-RPC.
    let jrpc = jsonrpc_call(router, "CancelTask", serde_json::json!({"id": task_id}), 11).await;
    let code = jrpc
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(|v| v.as_i64());
    assert_eq!(
        code,
        Some(-32002),
        "TaskNotCancelableError JSON-RPC code per spec §5.4"
    );
    assert_has_error_info(&jrpc, ErrorSlot::JsonRpcData, "TASK_NOT_CANCELABLE");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn cancel_nonexistent_task_is_task_not_found() {
    let router = compliance_router();
    let (status, _, err) = http_call(router, Method::POST, "/tasks/ghost:cancel", None).await;
    assert_eq!(status, 404);
    assert_has_error_info(&err, ErrorSlot::HttpDetails, "TASK_NOT_FOUND");
}

// ---------------------------------------------------------------------------
// Push-config CRUD
//
// CreateTaskPushNotificationConfig / GetTaskPushNotificationConfig /
// ListTaskPushNotificationConfigs / DeleteTaskPushNotificationConfig.
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn push_config_crud_roundtrip_over_jsonrpc() {
    let router = compliance_router();
    let (_, _, send_resp) = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-jrpc-push", "x")),
    )
    .await;
    let task_id = send_resp
        .get("task")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    // Create via JSON-RPC.
    let created = jsonrpc_call(
        router.clone(),
        "CreateTaskPushNotificationConfig",
        serde_json::json!({
            "id": "cfg-jrpc",
            "taskId": task_id,
            "url": "https://example.com/hook",
            "token": "tok",
            "authentication": {"scheme": "Bearer", "credentials": "c"},
        }),
        101,
    )
    .await;
    assert_eq!(
        created
            .get("result")
            .and_then(|r| r.get("id"))
            .and_then(|v| v.as_str()),
        Some("cfg-jrpc"),
        "JSON-RPC create must return the registered config"
    );

    // Get via JSON-RPC.
    let got = jsonrpc_call(
        router.clone(),
        "GetTaskPushNotificationConfig",
        serde_json::json!({"taskId": task_id, "id": "cfg-jrpc"}),
        102,
    )
    .await;
    assert_eq!(
        got.get("result")
            .and_then(|r| r.get("url"))
            .and_then(|v| v.as_str()),
        Some("https://example.com/hook")
    );

    // List via JSON-RPC.
    let listed = jsonrpc_call(
        router.clone(),
        "ListTaskPushNotificationConfigs",
        serde_json::json!({"taskId": task_id}),
        103,
    )
    .await;
    let configs = listed
        .get("result")
        .and_then(|r| r.get("configs"))
        .and_then(|v| v.as_array())
        .expect("configs array");
    assert_eq!(configs.len(), 1);

    // Delete via JSON-RPC.
    let deleted = jsonrpc_call(
        router.clone(),
        "DeleteTaskPushNotificationConfig",
        serde_json::json!({"taskId": task_id, "id": "cfg-jrpc"}),
        104,
    )
    .await;
    assert!(
        deleted.get("result").is_some(),
        "JSON-RPC delete must return a result envelope"
    );

    // Confirm via JSON-RPC List that the config is gone.
    let after_delete = jsonrpc_call(
        router,
        "ListTaskPushNotificationConfigs",
        serde_json::json!({"taskId": task_id}),
        105,
    )
    .await;
    let configs = after_delete
        .get("result")
        .and_then(|r| r.get("configs"))
        .and_then(|v| v.as_array())
        .unwrap();
    assert!(configs.is_empty());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn extended_agent_card_available_over_jsonrpc() {
    let router = compliance_router();
    let resp = jsonrpc_call(router, "GetExtendedAgentCard", serde_json::json!({}), 77).await;
    // The compliance agent returns an extended card with the
    // distinguishing description string.
    assert_eq!(
        resp.get("result")
            .and_then(|r| r.get("description"))
            .and_then(|v| v.as_str()),
        Some("turul-a2a compliance reference (extended)"),
        "JSON-RPC GetExtendedAgentCard must return the executor-supplied extended card"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn subscribe_to_task_terminal_returns_unsupported_operation() {
    // Per A2A spec §3.1.6: subscribing to an already-terminal task
    // MUST return UnsupportedOperationError.
    // `ComplianceAgent` completes synchronously, so the task we
    // create via send is immediately terminal.
    let router = compliance_router();
    let (_, _, send_resp) = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-sub", "x")),
    )
    .await;
    let task_id = send_resp
        .get("task")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    let (status, _, err) = http_call(
        router,
        Method::GET,
        &format!("/tasks/{task_id}:subscribe"),
        None,
    )
    .await;
    assert_eq!(status, 400, "UnsupportedOperationError HTTP status");
    assert_has_error_info(&err, ErrorSlot::HttpDetails, "UNSUPPORTED_OPERATION");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn push_config_crud_roundtrip_over_http() {
    let router = compliance_router();
    let (_, _, send_resp) = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-push", "x")),
    )
    .await;
    let task_id = send_resp
        .get("task")
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    // Create.
    let body = serde_json::json!({
        "id": "cfg-compliance",
        "taskId": task_id,
        "url": "https://example.com/hook",
        "token": "tok",
        "authentication": {"scheme": "Bearer", "credentials": "c"},
    });
    let (status, _, created) = http_call(
        router.clone(),
        Method::POST,
        &format!("/tasks/{task_id}/pushNotificationConfigs"),
        Some(body.to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        created.get("id").and_then(|v| v.as_str()),
        Some("cfg-compliance")
    );

    // Get.
    let (status, _, got) = http_call(
        router.clone(),
        Method::GET,
        &format!("/tasks/{task_id}/pushNotificationConfigs/cfg-compliance"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        got.get("url").and_then(|v| v.as_str()),
        Some("https://example.com/hook")
    );

    // List.
    let (status, _, list) = http_call(
        router.clone(),
        Method::GET,
        &format!("/tasks/{task_id}/pushNotificationConfigs"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let configs = list
        .get("configs")
        .and_then(|v| v.as_array())
        .expect("configs array");
    assert_eq!(configs.len(), 1);

    // Delete (idempotent; re-delete returns success).
    let (status, _, _) = http_call(
        router.clone(),
        Method::DELETE,
        &format!("/tasks/{task_id}/pushNotificationConfigs/cfg-compliance"),
        None,
    )
    .await;
    assert_eq!(status, 200);

    // Confirm deletion via List.
    let (_, _, list) = http_call(
        router,
        Method::GET,
        &format!("/tasks/{task_id}/pushNotificationConfigs"),
        None,
    )
    .await;
    let configs = list.get("configs").and_then(|v| v.as_array()).unwrap();
    assert!(configs.is_empty(), "Delete must remove the config");
}

// ---------------------------------------------------------------------------
// A2A-Version header contract
//
// Two explicit tests, each pinning one behaviour so a regression
// flips exactly one assertion:
//
// - Default build (no `compat-v03`): missing header MUST return
//   400 VERSION_NOT_SUPPORTED.
// - `compat-v03` feature build: missing header MUST be accepted so
//   a2a-sdk 0.3.x clients keep working.
// ---------------------------------------------------------------------------

#[cfg(not(feature = "compat-v03"))]
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a2a_version_missing_rejected_with_400_strict() {
    let router = compliance_router();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/message:send")
        .header("content-type", "application/json")
        .body(Body::from(http_send_body("m-no-version", "x")))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status().as_u16(),
        400,
        "default (strict) build MUST reject missing A2A-Version with 400"
    );
    let bytes = resp.into_body().collect(usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_has_error_info(&body, ErrorSlot::HttpDetails, "VERSION_NOT_SUPPORTED");
}

#[cfg(feature = "compat-v03")]
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a2a_version_missing_accepted_under_compat_v03() {
    let router = compliance_router();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/message:send")
        .header("content-type", "application/json")
        .body(Body::from(http_send_body("m-no-version", "x")))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert!(
        resp.status().is_success(),
        "compat-v03 build MUST accept missing A2A-Version (a2a-sdk 0.3.x compatibility), got {}",
        resp.status()
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a2a_version_unsupported_value_always_rejected() {
    let router = compliance_router();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/message:send")
        .header("content-type", "application/json")
        .header("A2A-Version", "9.9")
        .body(Body::from(http_send_body("m-bad-version", "x")))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status().as_u16(),
        400,
        "unsupported A2A-Version must always be rejected with 400 \
         regardless of compat feature"
    );
    let bytes = resp.into_body().collect(usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_has_error_info(&body, ErrorSlot::HttpDetails, "VERSION_NOT_SUPPORTED");
}

// ---------------------------------------------------------------------------
// JSON-RPC method-name compliance
//
// Spec requires PascalCase method names matching the proto service
// method. An unknown method must return code -32601 (Method Not
// Found) per JSON-RPC 2.0.
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_unknown_method_returns_method_not_found() {
    let router = compliance_router();
    let resp = jsonrpc_call(router, "NonExistentMethod", serde_json::json!({}), 1).await;
    let code = resp
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(|v| v.as_i64());
    assert_eq!(code, Some(-32601), "JSON-RPC Method Not Found per spec");
}

// ---------------------------------------------------------------------------
// Skill-level security_requirements round-trip across every
// build-materializable card transport.
//
// The A2A proto has exactly one public-card RPC: HTTP discovery at
// `/.well-known/agent-card.json`. The extended card is served over
// HTTP at `/extendedAgentCard`, over JSON-RPC as
// `GetExtendedAgentCard`, and over gRPC as
// `A2AService.GetExtendedAgentCard`. There is no `GetAgentCard` /
// `A2AService.GetAgentCard` in the proto.
// ---------------------------------------------------------------------------

/// Executor whose public + extended cards both carry the same
/// skill-level `SecurityRequirement`, declaring the scheme in
/// `security_schemes` so build-time validation is satisfied.
struct SkillSecurityRoundtripExecutor;

#[async_trait]
impl AgentExecutor for SkillSecurityRoundtripExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _msg: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let mut p = task.as_proto().clone();
        p.status = Some(turul_a2a_proto::TaskStatus {
            state: turul_a2a_proto::TaskState::Completed.into(),
            message: None,
            timestamp: None,
        });
        *task = Task::try_from(p).unwrap();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        skill_security_card("skill-security round-trip agent")
    }

    fn extended_agent_card(
        &self,
        _claims: Option<&serde_json::Value>,
    ) -> Option<turul_a2a_proto::AgentCard> {
        Some(skill_security_card(
            "skill-security round-trip agent (extended)",
        ))
    }
}

fn skill_security_card(description: &str) -> turul_a2a_proto::AgentCard {
    let mut schemes_map = HashMap::new();
    schemes_map.insert(
        "bearer".to_string(),
        turul_a2a_proto::SecurityScheme {
            scheme: Some(
                turul_a2a_proto::security_scheme::Scheme::HttpAuthSecurityScheme(
                    turul_a2a_proto::HttpAuthSecurityScheme {
                        description: String::new(),
                        scheme: "Bearer".into(),
                        bearer_format: "JWT".into(),
                    },
                ),
            ),
        },
    );
    let mut skill_schemes = HashMap::new();
    skill_schemes.insert(
        "bearer".to_string(),
        turul_a2a_proto::StringList {
            list: vec!["read".into(), "write".into()],
        },
    );
    turul_a2a_proto::AgentCard {
        name: "skill-security-roundtrip".into(),
        description: description.into(),
        supported_interfaces: vec![turul_a2a_proto::AgentInterface {
            url: "http://127.0.0.1:0".into(),
            protocol_binding: "HTTP+JSON".into(),
            tenant: String::new(),
            protocol_version: "1.0".into(),
        }],
        provider: None,
        version: "1.0.0".into(),
        documentation_url: None,
        capabilities: Some(turul_a2a_proto::AgentCapabilities {
            streaming: Some(false),
            push_notifications: Some(false),
            extensions: vec![],
            extended_agent_card: Some(true),
        }),
        security_schemes: schemes_map,
        security_requirements: vec![],
        default_input_modes: vec!["text/plain".into()],
        default_output_modes: vec!["text/plain".into()],
        skills: vec![turul_a2a_proto::AgentSkill {
            id: "search".into(),
            name: "Search".into(),
            description: "Skill with skill-level security".into(),
            tags: vec!["skill-security".into()],
            examples: vec![],
            input_modes: vec!["text/plain".into()],
            output_modes: vec!["text/plain".into()],
            security_requirements: vec![turul_a2a_proto::SecurityRequirement {
                schemes: skill_schemes,
            }],
        }],
        signatures: vec![],
        icon_url: None,
    }
}

fn skill_security_compliance_router() -> turul_a2a::A2aHandler {
    A2aServer::builder()
        .executor(SkillSecurityRoundtripExecutor)
        .storage(InMemoryA2aStorage::new())
        .build()
        .expect("skill-security round-trip server build")
        .handler()
}

/// Canonicalize a JSON `skills[0].securityRequirements` array so
/// map-order differences do not cause spurious inequality.
fn canonicalize(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted: std::collections::BTreeMap<String, serde_json::Value> =
                std::collections::BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize(v));
            }
            serde_json::to_value(sorted).unwrap()
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(canonicalize).collect())
        }
        other => other.clone(),
    }
}

fn skill_requirements_of(card: &serde_json::Value) -> serde_json::Value {
    canonicalize(
        card.pointer("/skills/0/securityRequirements")
            .expect("skills[0].securityRequirements present on card"),
    )
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn agent_card_with_skill_level_security_roundtrips_via_all_card_paths() {
    let router = skill_security_compliance_router();

    // HTTP public discovery — the only normative path for the public card.
    let (status, _, public_card) = http_call(
        router.clone(),
        Method::GET,
        "/.well-known/agent-card.json",
        None,
    )
    .await;
    assert_eq!(status, 200);
    let public_reqs = skill_requirements_of(&public_card);
    assert!(
        public_reqs
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false),
        "public card must expose the skill-level securityRequirements"
    );

    // HTTP extended card.
    let (status, _, http_extended) =
        http_call(router.clone(), Method::GET, "/extendedAgentCard", None).await;
    assert_eq!(status, 200);
    let http_extended_reqs = skill_requirements_of(&http_extended);
    assert_eq!(
        http_extended_reqs, public_reqs,
        "HTTP extended card skill requirements MUST match public card"
    );

    // JSON-RPC GetExtendedAgentCard. `GetAgentCard` / `A2AService.GetAgentCard`
    // are not present in the proto service (only `GetExtendedAgentCard`),
    // so no JSON-RPC arm exists for the public card — HTTP discovery is
    // its sole transport.
    let jrpc = jsonrpc_call(
        router.clone(),
        "GetExtendedAgentCard",
        serde_json::json!({}),
        1,
    )
    .await;
    let jrpc_card = jrpc.get("result").expect("result envelope present");
    let jrpc_reqs = skill_requirements_of(jrpc_card);
    assert_eq!(
        jrpc_reqs, public_reqs,
        "JSON-RPC extended card skill requirements MUST match public card"
    );
}

#[cfg(feature = "grpc")]
use common::{VersionedChannel, with_a2a_version};

#[cfg(feature = "grpc")]
mod skill_security_grpc_roundtrip {
    use super::*;
    use std::net::SocketAddr;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::Request;
    use turul_a2a_proto::grpc::A2aServiceClient;

    /// One server: the HTTP router, and gRPC served on the returned
    /// address.
    async fn spawn_grpc() -> (turul_a2a::A2aHandler, SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = A2aServer::builder()
            .executor(SkillSecurityRoundtripExecutor)
            .storage(InMemoryA2aStorage::new())
            .bind(([127, 0, 0, 1], 0))
            .build()
            .expect("server build");
        let (http_router, grpc_router) =
            (server.handler(), server.grpc_router().expect("grpc router"));
        let handle = tokio::spawn(async move {
            let _ = grpc_router
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await;
        });
        crate::common::wait_grpc_ready(addr).await;
        (http_router, addr, handle)
    }

    /// gRPC `A2AService.GetExtendedAgentCard` arm of the extended-card
    /// skill-requirements round-trip parity check.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn extended_card_skill_requirements_roundtrip_over_grpc() {
        let (http_router, addr, _handle) = spawn_grpc().await;
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        let mut client: A2aServiceClient<VersionedChannel> =
            A2aServiceClient::with_interceptor(channel, with_a2a_version as _);
        let resp = client
            .get_extended_agent_card(Request::new(turul_a2a_proto::GetExtendedAgentCardRequest {
                tenant: String::new(),
            }))
            .await
            .expect("grpc extended card")
            .into_inner();
        let card_json = serde_json::to_value(&resp).expect("serialize proto card");
        let grpc_reqs = skill_requirements_of(&card_json);

        // Fetch the public card via HTTP from the same server.
        let (status, _, public_card) = http_call(
            http_router,
            Method::GET,
            "/.well-known/agent-card.json",
            None,
        )
        .await;
        assert_eq!(status, 200);
        let public_reqs = skill_requirements_of(&public_card);

        assert_eq!(
            grpc_reqs, public_reqs,
            "gRPC extended card skill requirements MUST match public card"
        );
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_list_tasks_returns_paginated_result() {
    let router = compliance_router();
    let _ = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-compliance-jrpc-list", "x")),
    )
    .await;
    let resp = jsonrpc_call(router, "ListTasks", serde_json::json!({}), 3).await;
    let result = resp.get("result").expect("result present");
    assert!(result.get("tasks").and_then(|v| v.as_array()).is_some());
    assert!(result.get("nextPageToken").is_some());
    assert!(result.get("pageSize").is_some());
    assert!(result.get("totalSize").is_some());
}

// ---------------------------------------------------------------------------
// Streaming
//
// SendStreamingMessage opens an SSE stream. Compliance contract:
// - Content-Type: text/event-stream
// - First event is a Task (spec §3.1.5)
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn send_streaming_message_returns_text_event_stream() {
    let router = compliance_router();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/message:stream")
        .header("A2A-Version", "1.0")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(Body::from(http_send_body("m-compliance-stream", "x")))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.starts_with("text/event-stream"),
        "streaming response must use text/event-stream; got {ct}"
    );
    // The stream opens with the Task (spec §3.1.2) and ends after the
    // terminal event; full sequencing semantics are covered in
    // `stream_contract_tests.rs`.
    let events = common::read_sse(resp.into_body(), std::time::Duration::from_secs(5))
        .await
        .closed();
    assert!(
        events[0].get("task").is_some(),
        "first event must be the Task, got {events:?}"
    );
    assert_eq!(
        events.last().unwrap()["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED",
        "the terminal event is last, got {events:?}"
    );
}

/// `TaskStatus.timestamp` is a `google.protobuf.Timestamp`; the proto3
/// JSON mapping writes it as RFC 3339 with a "Z" offset
/// (https://protobuf.dev/programming-guides/json/). Every response that
/// carries a status timestamp uses that form: send, GetTask on both
/// bindings, and the stream's snapshot and status updates.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn status_timestamps_are_rfc3339_with_z() {
    fn assert_z(ts: &serde_json::Value, what: &str) {
        let s = ts
            .as_str()
            .unwrap_or_else(|| panic!("{what}: status.timestamp missing"));
        assert!(
            s.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(s).is_ok(),
            "{what}: {s} is not Z-normalised RFC 3339"
        );
    }

    let router = compliance_router();
    let (status, _, sent) = http_call(
        router.clone(),
        Method::POST,
        "/message:send",
        Some(http_send_body("m-ts", "x")),
    )
    .await;
    assert_eq!(status, 200, "{sent}");
    assert_z(&sent["task"]["status"]["timestamp"], "SendMessage");
    let task_id = sent["task"]["id"].as_str().unwrap();

    let (_, _, got) = http_call(
        router.clone(),
        Method::GET,
        &format!("/tasks/{task_id}"),
        None,
    )
    .await;
    assert_z(&got["status"]["timestamp"], "HTTP GetTask");
    let rpc = jsonrpc_call(
        router.clone(),
        "GetTask",
        serde_json::json!({"id": task_id}),
        5,
    )
    .await;
    assert_z(&rpc["result"]["status"]["timestamp"], "JSON-RPC GetTask");

    let req = Request::builder()
        .method(Method::POST)
        .uri("/message:stream")
        .header("A2A-Version", "1.0")
        .header("content-type", "application/json")
        .body(Body::from(http_send_body("m-ts-stream", "x")))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    let events = common::read_sse(resp.into_body(), std::time::Duration::from_secs(5))
        .await
        .closed();
    assert_z(&events[0]["task"]["status"]["timestamp"], "stream snapshot");
    for event in &events[1..] {
        if let Some(status) = event.get("statusUpdate") {
            assert_z(&status["status"]["timestamp"], "stream status update");
        }
    }
}

// =========================================================
// gRPC transport parity
// =========================================================
//
// These tests extend the compliance matrix from
// {HTTP+JSON, JSON-RPC} to {HTTP+JSON, JSON-RPC, gRPC} when the
// `grpc` feature is enabled. They prove two invariants:
//
//   1. Storage parity: a task created via HTTP+JSON is visible to a
//      gRPC client on the same underlying storage — "storage is the
//      source of truth" crosses transports.
//   2. Error parity: `A2aError` variants surface with identical
//      `ErrorInfo.reason` strings and the canonical
//      `a2a-protocol.org` domain on all three transports. A bug in a
//      `core_*` function MUST produce an identically-labeled failure
//      on HTTP, JSON-RPC, and gRPC.

#[cfg(feature = "grpc")]
mod grpc_parity {
    use super::*;
    use std::net::SocketAddr;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::Request;
    use tonic_types::StatusExt;
    use turul_a2a_proto::grpc::A2aServiceClient;

    async fn channel(addr: SocketAddr) -> tonic::transport::Channel {
        tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .expect("endpoint")
            .connect()
            .await
            .expect("connect")
    }

    async fn grpc_client(addr: SocketAddr) -> A2aServiceClient<VersionedChannel> {
        A2aServiceClient::with_interceptor(channel(addr).await, with_a2a_version as _)
    }

    /// One compliance `A2aServer` serving HTTP + JSON-RPC (the returned
    /// router) and gRPC (on the returned address) over one shared
    /// state. The caller holds the join handle for the test's lifetime.
    async fn dual_transport_harness() -> (turul_a2a::A2aHandler, SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let grpc_addr = listener.local_addr().expect("local_addr");
        let server = A2aServer::builder()
            .executor(ComplianceAgent)
            .storage(InMemoryA2aStorage::new())
            .bind(([127, 0, 0, 1], 0))
            .build()
            .expect("compliance server");
        let (http_router, grpc_router) =
            (server.handler(), server.grpc_router().expect("grpc router"));
        let handle = tokio::spawn(async move {
            let _ = grpc_router
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await;
        });
        crate::common::wait_grpc_ready(grpc_addr).await;
        (http_router, grpc_addr, handle)
    }

    /// Same task written via HTTP must be readable via gRPC.
    /// Proves the storage layer sits below the transport adapters.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn http_write_is_visible_via_grpc_get_task() {
        let (router, grpc_addr, _guard) = dual_transport_harness().await;

        // HTTP SendMessage → task_id
        let (status, _, body) = http_call(
            router.clone(),
            Method::POST,
            "/message:send",
            Some(http_send_body("cross-1", "cross transport")),
        )
        .await;
        assert_eq!(status, 200);
        let task_id = body
            .get("task")
            .and_then(|t| t.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        assert!(!task_id.is_empty());

        // gRPC GetTask on same id → same task.
        let mut grpc = grpc_client(grpc_addr).await;
        let got = grpc
            .get_task(Request::new(turul_a2a_proto::GetTaskRequest {
                tenant: String::new(),
                id: task_id.clone(),
                history_length: None,
            }))
            .await
            .expect("grpc get_task ok")
            .into_inner();
        assert_eq!(got.id, task_id);
    }

    /// `TaskNotFound` surfaces the same `reason` + `domain` across
    /// all three transports.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn task_not_found_error_parity_http_jsonrpc_grpc() {
        let (router, grpc_addr, _guard) = dual_transport_harness().await;

        // HTTP
        let (http_status, _, http_body) =
            http_call(router.clone(), Method::GET, "/tasks/does-not-exist", None).await;
        assert_eq!(http_status, 404);
        assert_has_error_info(&http_body, ErrorSlot::HttpDetails, "TASK_NOT_FOUND");

        // JSON-RPC
        let jr = jsonrpc_call(
            router,
            "GetTask",
            serde_json::json!({"id": "does-not-exist"}),
            1,
        )
        .await;
        assert_eq!(
            jr.get("error")
                .and_then(|e| e.get("code"))
                .and_then(|v| v.as_i64()),
            Some(-32001)
        );
        assert_has_error_info(&jr, ErrorSlot::JsonRpcData, "TASK_NOT_FOUND");

        // gRPC
        let mut grpc = grpc_client(grpc_addr).await;
        let err = grpc
            .get_task(Request::new(turul_a2a_proto::GetTaskRequest {
                tenant: String::new(),
                id: "does-not-exist".into(),
                history_length: None,
            }))
            .await
            .expect_err("grpc must NOT_FOUND");
        assert_eq!(err.code(), tonic::Code::NotFound);
        let info = err.get_details_error_info().expect("ErrorInfo");
        assert_eq!(info.reason, "TASK_NOT_FOUND");
        assert_eq!(info.domain, "a2a-protocol.org");
    }

    /// Terminal-subscribe: `UnsupportedOperation` surfaces with the
    /// same `UNSUPPORTED_OPERATION` reason on every transport.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn terminal_subscribe_error_parity_http_jsonrpc_grpc() {
        let (router, grpc_addr, _guard) = dual_transport_harness().await;

        // Create + complete a task via HTTP so all three transports
        // see the same terminal state.
        let (status, _, body) = http_call(
            router.clone(),
            Method::POST,
            "/message:send",
            Some(http_send_body("t-sub", "terminal for subscribe parity")),
        )
        .await;
        assert_eq!(status, 200);
        let task_id = body
            .get("task")
            .and_then(|t| t.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();

        // JSON-RPC SubscribeToTask → error -32004 + UNSUPPORTED_OPERATION.
        let jr = jsonrpc_call(
            router,
            "SubscribeToTask",
            serde_json::json!({"id": task_id}),
            1,
        )
        .await;
        assert_eq!(
            jr.get("error")
                .and_then(|e| e.get("code"))
                .and_then(|v| v.as_i64()),
            Some(-32004)
        );
        assert_has_error_info(&jr, ErrorSlot::JsonRpcData, "UNSUPPORTED_OPERATION");

        // gRPC SubscribeToTask → FAILED_PRECONDITION + UNSUPPORTED_OPERATION.
        let mut grpc = grpc_client(grpc_addr).await;
        let err = grpc
            .subscribe_to_task(Request::new(turul_a2a_proto::SubscribeToTaskRequest {
                tenant: String::new(),
                id: task_id,
            }))
            .await
            .expect_err("grpc must reject terminal");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        let info = err.get_details_error_info().expect("ErrorInfo");
        assert_eq!(info.reason, "UNSUPPORTED_OPERATION");
        assert_eq!(info.domain, "a2a-protocol.org");
    }

    /// Cancel of a terminal task: `TaskNotCancelable` surfaces with the
    /// spec §5.4 code on every transport — 400, -32002, FAILED_PRECONDITION.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn task_not_cancelable_error_parity_http_jsonrpc_grpc() {
        let (router, grpc_addr, _guard) = dual_transport_harness().await;
        let (status, _, body) = http_call(
            router.clone(),
            Method::POST,
            "/message:send",
            Some(http_send_body("t-cancel", "terminal for cancel parity")),
        )
        .await;
        assert_eq!(status, 200);
        let task_id = body["task"]["id"].as_str().expect("task id").to_string();

        let (http_status, _, http_body) = http_call(
            router.clone(),
            Method::POST,
            &format!("/tasks/{task_id}:cancel"),
            None,
        )
        .await;
        assert_eq!(http_status, 400);
        assert_has_error_info(&http_body, ErrorSlot::HttpDetails, "TASK_NOT_CANCELABLE");

        let jr = jsonrpc_call(router, "CancelTask", serde_json::json!({"id": task_id}), 1).await;
        assert_eq!(jr["error"]["code"], -32002);
        assert_has_error_info(&jr, ErrorSlot::JsonRpcData, "TASK_NOT_CANCELABLE");

        let mut grpc = grpc_client(grpc_addr).await;
        let err = grpc
            .cancel_task(Request::new(turul_a2a_proto::CancelTaskRequest {
                tenant: String::new(),
                id: task_id,
                metadata: None,
            }))
            .await
            .expect_err("grpc must reject cancel of a terminal task");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        let info = err.get_details_error_info().expect("ErrorInfo");
        assert_eq!(info.reason, "TASK_NOT_CANCELABLE");
        assert_eq!(info.domain, "a2a-protocol.org");
    }

    async fn grpc_get_task_with_version(
        addr: SocketAddr,
        version: Option<&'static str>,
    ) -> Result<turul_a2a_proto::Task, tonic::Status> {
        let mut client = A2aServiceClient::new(channel(addr).await);
        let mut req = Request::new(turul_a2a_proto::GetTaskRequest {
            tenant: String::new(),
            id: "no-such-task".into(),
            history_length: None,
        });
        if let Some(v) = version {
            req.metadata_mut().insert(
                "a2a-version",
                tonic::metadata::MetadataValue::from_static(v),
            );
        }
        client.get_task(req).await.map(|r| r.into_inner())
    }

    fn assert_version_not_supported(status: &tonic::Status) {
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status:?}");
        let info = status.get_details_error_info().expect("ErrorInfo");
        assert_eq!(info.reason, "VERSION_NOT_SUPPORTED");
        assert_eq!(info.domain, "a2a-protocol.org");
    }

    /// Spec §3.6.2 / §10.2: the server validates `a2a-version` metadata;
    /// an unsupported version is `VersionNotSupportedError`.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn grpc_unsupported_a2a_version_is_version_not_supported() {
        let (_router, grpc_addr, _guard) = dual_transport_harness().await;
        let err = grpc_get_task_with_version(grpc_addr, Some("2.0"))
            .await
            .expect_err("unsupported version must be rejected");
        assert_version_not_supported(&err);
    }

    /// Spec §3.6: patch numbers are not considered — `1.0.1` is `1.0`, and
    /// the call reaches the handler (here: TaskNotFound).
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn grpc_patch_version_reaches_handler() {
        let (_router, grpc_addr, _guard) = dual_transport_harness().await;
        let err = grpc_get_task_with_version(grpc_addr, Some("1.0.1"))
            .await
            .expect_err("unknown task");
        assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
    }

    /// Spec §3.6.2: an absent version means 0.3, which the strict build
    /// does not serve.
    #[cfg(not(feature = "compat-v03"))]
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn grpc_missing_a2a_version_is_version_not_supported_strict() {
        let (_router, grpc_addr, _guard) = dual_transport_harness().await;
        let err = grpc_get_task_with_version(grpc_addr, None)
            .await
            .expect_err("missing version must be rejected");
        assert_version_not_supported(&err);
    }
}
