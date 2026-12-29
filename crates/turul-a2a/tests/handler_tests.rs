//! Handler integration tests — exercise handlers through HTTP via storage.
//!
//! Tests cover exact response envelopes, ErrorInfo on error paths,
//! owner/tenant scoping, historyLength, pagination, and push config CRUD.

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

/// Test executor that transitions task to Working then Completed.
struct CompletingExecutor;

#[async_trait::async_trait]
impl AgentExecutor for CompletingExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _message: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), A2aError> {
        // Move to Working, then Completed
        let mut proto = task.as_proto().clone();
        proto.status = Some(turul_a2a_proto::TaskStatus {
            state: turul_a2a_proto::TaskState::Completed.into(),
            message: None,
            timestamp: None,
        });
        proto.artifacts.push(turul_a2a_proto::Artifact {
            artifact_id: "result-1".into(),
            name: "Result".into(),
            description: String::new(),
            parts: vec![turul_a2a_proto::Part {
                content: Some(turul_a2a_proto::part::Content::Text("done".into())),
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
        test_agent_card()
    }
}

fn test_agent_card() -> turul_a2a_proto::AgentCard {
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
            streaming: Some(false),
            push_notifications: Some(true),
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

async fn json_response(
    router: turul_a2a::A2aHandler,
    req: Request<Body>,
) -> (u16, serde_json::Value) {
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let body = resp.into_body().collect(usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&body).unwrap_or_default();
    (status, json)
}

fn send_message_json(message_id: &str, text: &str) -> String {
    serde_json::json!({
        "message": {
            "messageId": message_id,
            "role": "ROLE_USER",
            "parts": [{"text": text}]
        }
    })
    .to_string()
}

// =========================================================
// SendMessage — response envelope is SendMessageResponse
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn send_message_returns_send_message_response_with_task() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-1", "hello")))
        .unwrap();

    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);

    // SendMessageResponse has oneof: task or message
    // Our executor completes the task, so we expect "task" variant
    assert!(
        body.get("task").is_some() || body.get("message").is_some(),
        "SendMessageResponse must have 'task' or 'message' field, got: {body}"
    );

    if let Some(task) = body.get("task") {
        assert!(task.get("id").is_some(), "Task must have id");
        assert!(task.get("status").is_some(), "Task must have status");
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn send_message_tenant_prefixed_works() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::post("/acme/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-t", "hello tenant")))
        .unwrap();

    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert!(
        body.get("task").is_some() || body.get("message").is_some(),
        "Tenant-prefixed SendMessage must return valid response"
    );
}

// =========================================================
// GetTask — returns Task with correct fields
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_returns_task_after_send() {
    let state = test_state();
    let router = turul_a2a::A2aHandler::new(state.clone());

    // First: send a message to create a task
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-g1", "create task")))
        .unwrap();
    let (_, send_body) = json_response(router, req).await;
    let task_id = send_body["task"]["id"].as_str().unwrap();

    // Then: get the task
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get(format!("/tasks/{task_id}"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert_eq!(body["id"].as_str().unwrap(), task_id);
    assert!(body.get("status").is_some());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_nonexistent_returns_404_with_error_info() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::get("/tasks/nonexistent-id")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();

    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 404);

    // Must have ErrorInfo
    let details = body["error"]["details"].as_array().unwrap();
    assert!(!details.is_empty());
    assert_eq!(
        details[0]["@type"],
        "type.googleapis.com/google.rpc.ErrorInfo"
    );
    assert_eq!(details[0]["reason"], "TASK_NOT_FOUND");
    assert_eq!(details[0]["domain"], "a2a-protocol.org");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn get_task_history_length_zero_omits_history() {
    let state = test_state();

    // Create task via send
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-hl", "with history")))
        .unwrap();
    let (_, send_body) = json_response(router, req).await;
    let task_id = send_body["task"]["id"].as_str().unwrap();

    // Baseline: without historyLength the task's history holds the user
    // message, so omission below is a real effect of the parameter.
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/tasks/{task_id}"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    let history = body["history"].as_array().expect("baseline history");
    assert_eq!(history.len(), 1, "{body}");
    assert_eq!(history[0]["messageId"], "m-hl");

    // Spec 3.2.4: historyLength=0 → the `history` field SHOULD be omitted.
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get(format!("/tasks/{task_id}?historyLength=0"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert!(
        body.get("history").is_none(),
        "historyLength=0 should omit history: {body}"
    );
}

// =========================================================
// CancelTask — TaskNotCancelable (400) on terminal, 200 on cancelable
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn cancel_completed_task_returns_task_not_cancelable_with_error_info() {
    let state = test_state();

    // Create and complete a task
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-c", "complete me")))
        .unwrap();
    let (_, send_body) = json_response(router, req).await;
    let task_id = send_body["task"]["id"].as_str().unwrap();

    // Cancel the completed task
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::post(format!("/tasks/{task_id}:cancel"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 400);

    let details = body["error"]["details"].as_array().unwrap();
    assert_eq!(details[0]["reason"], "TASK_NOT_CANCELABLE");
    assert_eq!(details[0]["domain"], "a2a-protocol.org");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn cancel_nonexistent_task_returns_404_with_error_info() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::post("/tasks/no-such-task:cancel")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 404);

    let details = body["error"]["details"].as_array().unwrap();
    assert_eq!(details[0]["reason"], "TASK_NOT_FOUND");
}

// =========================================================
// ListTasks — pagination fields always present
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn list_tasks_returns_required_pagination_fields() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::get("/tasks")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();

    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);

    // All REQUIRED per proto ListTasksResponse
    assert!(body.get("tasks").is_some(), "must have tasks array");
    assert!(
        body.get("nextPageToken").is_some(),
        "must have nextPageToken"
    );
    assert!(body.get("pageSize").is_some(), "must have pageSize");
    assert!(body.get("totalSize").is_some(), "must have totalSize");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn list_tasks_empty_result_still_has_all_fields() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::get("/tasks")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();

    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert_eq!(body["tasks"].as_array().unwrap().len(), 0);
    assert_eq!(body["totalSize"], 0);
}

// =========================================================
// Push notification config — CRUD through HTTP
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn push_config_crud_through_http() {
    let state = test_state();

    // Create a task first
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-pc", "for push")))
        .unwrap();
    let (_, send_body) = json_response(router, req).await;
    let task_id = send_body["task"]["id"].as_str().unwrap();

    // Create push config
    let router = turul_a2a::A2aHandler::new(state.clone());
    let config_body = serde_json::json!({
        "taskId": task_id,
        "url": "https://example.com/webhook"
    })
    .to_string();
    let req = Request::post(format!("/tasks/{task_id}/pushNotificationConfigs"))
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(config_body))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert!(
        !body["id"].as_str().unwrap_or("").is_empty(),
        "config must have server-generated id"
    );
    let config_id = body["id"].as_str().unwrap();

    // Get push config
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!(
        "/tasks/{task_id}/pushNotificationConfigs/{config_id}"
    ))
    .header("a2a-version", "1.0")
    .body(Body::empty())
    .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert_eq!(body["id"].as_str().unwrap(), config_id);

    // List push configs
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/tasks/{task_id}/pushNotificationConfigs"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert!(body.get("configs").is_some());

    // Delete push config
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::builder()
        .method("DELETE")
        .uri(format!(
            "/tasks/{task_id}/pushNotificationConfigs/{config_id}"
        ))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 200);

    // Get after delete returns 404
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get(format!(
        "/tasks/{task_id}/pushNotificationConfigs/{config_id}"
    ))
    .header("a2a-version", "1.0")
    .body(Body::empty())
    .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 404);
}

// =========================================================
// Agent card discovery — exact paths
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn well_known_agent_card_has_all_required_fields() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::get("/.well-known/agent-card.json")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert!(body.get("name").is_some());
    assert!(body.get("description").is_some());
    assert!(body.get("version").is_some());
    assert!(body.get("supportedInterfaces").is_some());
    assert!(body.get("capabilities").is_some());
    assert!(body.get("defaultInputModes").is_some());
    assert!(body.get("defaultOutputModes").is_some());
}

// =========================================================
// Tenant isolation — tenant from path actually scopes data
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn tenant_prefixed_send_scopes_to_tenant() {
    let state = test_state();

    // Create task under tenant "acme"
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/acme/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-ta", "acme task")))
        .unwrap();
    let (status, send_body) = json_response(router, req).await;
    assert_eq!(status, 200);
    let task_id = send_body["task"]["id"].as_str().unwrap();

    // Get the task under tenant "acme" — should find it
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/acme/tasks/{task_id}"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 200, "Task should be visible under its own tenant");

    // Get the same task under default (no tenant) — should NOT find it
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/tasks/{task_id}"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(
        status, 404,
        "Task should be invisible under different tenant"
    );

    // Get the same task under tenant "other" — should NOT find it
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/other/tasks/{task_id}"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 404, "Task should be invisible under wrong tenant");

    // List under "acme" should include it
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get("/acme/tasks")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert_eq!(body["totalSize"], 1);

    // List under default should NOT include it
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get("/tasks")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["totalSize"], 0,
        "Default tenant should not see acme's tasks"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn tenant_prefixed_cancel_scopes_to_tenant() {
    let state = test_state();

    // Create task under "acme"
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/acme/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json("m-tc", "cancel me")))
        .unwrap();
    let (_, send_body) = json_response(router, req).await;
    let task_id = send_body["task"]["id"].as_str().unwrap();

    // Cancel under wrong tenant — should fail (404)
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post(format!("/other/tasks/{task_id}:cancel"))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 404, "Cancel under wrong tenant should return 404");
}

// =========================================================
// ListTasks status filter — actually narrows results
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn list_tasks_status_filter_narrows_results() {
    let state = test_state();

    // Create 2 tasks — both will complete (executor completes them)
    for i in 0..2 {
        let router = turul_a2a::A2aHandler::new(state.clone());
        let req = Request::post("/message:send")
            .header("content-type", "application/json")
            .header("a2a-version", "1.0")
            .body(Body::from(send_message_json(&format!("m-sf-{i}"), "task")))
            .unwrap();
        json_response(router, req).await;
    }

    // List all — should see 2
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get("/tasks")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (_, body) = json_response(router, req).await;
    assert_eq!(body["totalSize"], 2);

    // List with status=TASK_STATE_COMPLETED — should see 2 (both completed)
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get("/tasks?status=TASK_STATE_COMPLETED")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (_, body) = json_response(router, req).await;
    assert_eq!(body["totalSize"], 2, "Both tasks should be completed");

    // List with status=TASK_STATE_WORKING — should see 0
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get("/tasks?status=TASK_STATE_WORKING")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (_, body) = json_response(router, req).await;
    assert_eq!(body["totalSize"], 0, "No tasks should be in working state");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn list_tasks_invalid_status_returns_400() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let req = Request::get("/tasks?status=NOT_A_REAL_STATE")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 400, "Invalid status value should return 400");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("status"),
        "Error message should mention status"
    );
}

// =========================================================
// Push config list pagination through HTTP
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn push_config_list_pagination_through_http() {
    let state = test_state();

    // Create a task
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_message_json(
            "m-pcp",
            "for push pagination",
        )))
        .unwrap();
    let (_, send_body) = json_response(router, req).await;
    let task_id = send_body["task"]["id"].as_str().unwrap();

    // Create 5 push configs
    for i in 0..5 {
        let router = turul_a2a::A2aHandler::new(state.clone());
        let config_body = serde_json::json!({
            "taskId": task_id,
            "url": format!("https://example.com/hook-{i}")
        })
        .to_string();
        let req = Request::post(format!("/tasks/{task_id}/pushNotificationConfigs"))
            .header("content-type", "application/json")
            .header("a2a-version", "1.0")
            .body(Body::from(config_body))
            .unwrap();
        let (status, _) = json_response(router, req).await;
        assert_eq!(status, 200);
    }

    // List with pageSize=2 — should paginate
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!(
        "/tasks/{task_id}/pushNotificationConfigs?pageSize=2"
    ))
    .header("a2a-version", "1.0")
    .body(Body::empty())
    .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    let configs = body["configs"].as_array().unwrap();
    assert_eq!(configs.len(), 2, "first page of five with pageSize=2");
    let mut seen: Vec<String> = configs
        .iter()
        .map(|c| c["url"].as_str().unwrap().to_string())
        .collect();
    let mut token = body["nextPageToken"].as_str().unwrap_or("").to_string();
    assert!(!token.is_empty(), "Should have nextPageToken for next page");

    // Follow the page tokens to the end: 2 + 2 + 1, no repeats, no gaps.
    let mut page_sizes = vec![configs.len()];
    while !token.is_empty() {
        let router = turul_a2a::A2aHandler::new(state.clone());
        let req = Request::get(format!(
            "/tasks/{task_id}/pushNotificationConfigs?pageSize=2&pageToken={token}"
        ))
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
        let (status, body) = json_response(router, req).await;
        assert_eq!(status, 200, "{body}");
        let configs = body["configs"].as_array().unwrap();
        page_sizes.push(configs.len());
        seen.extend(
            configs
                .iter()
                .map(|c| c["url"].as_str().unwrap().to_string()),
        );
        token = body["nextPageToken"].as_str().unwrap_or("").to_string();
        assert!(page_sizes.len() <= 3, "pagination must terminate");
    }
    assert_eq!(page_sizes, vec![2, 2, 1]);
    seen.sort();
    let expected: Vec<String> = (0..5)
        .map(|i| format!("https://example.com/hook-{i}"))
        .collect();
    assert_eq!(seen, expected);
}
