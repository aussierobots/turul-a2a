//! E2E tests: real TCP Rust client against real TCP Rust server.
//!
//! These tests bind a real A2aServer to localhost:0, get the assigned port,
//! and use A2aClient making actual HTTP requests over the network.
//! No tower mocks, no oneshot — real HTTP connections.

mod common;

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use turul_a2a::card_builder::AgentCardBuilder;
use turul_a2a::error::A2aError;
use turul_a2a::executor::AgentExecutor;
use turul_a2a::storage::InMemoryA2aStorage;
use turul_a2a_client::{
    A2aClient, A2aClientError, ClientAuth, ListTasksParams, MessageBuilder, StreamEvent,
};
use turul_a2a_types::{Message, Task, TaskState, TaskStatus};
use turul_http::{TcpConnector, hyper::Client};
use turul_rt::net::Net;

/// Plain HTTP on the current runtime's sockets.
fn http() -> Arc<dyn turul_a2a_client::HttpClient> {
    let connector = TcpConnector::new(Net::current().unwrap());
    Arc::new(Client::builder().connector(connector).build().unwrap())
}

// =========================================================
// Test executors
// =========================================================

struct CompletingExecutor;

#[async_trait::async_trait]
impl AgentExecutor for CompletingExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _msg: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), A2aError> {
        task.push_text_artifact("tcp-art", "Result", "tcp e2e result");
        task.complete();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("TCP E2E Agent", "1.0.0")
            .description("Agent for real TCP E2E tests")
            .url("http://localhost", "JSONRPC", "1.0")
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .streaming(true)
            .build()
            .unwrap()
    }
}

struct PausingExecutor;

#[async_trait::async_trait]
impl AgentExecutor for PausingExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _msg: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), A2aError> {
        // First call: pause at INPUT_REQUIRED
        // Second call (continuation): complete
        if task.history().len() <= 1 {
            task.set_status(TaskStatus::new(TaskState::InputRequired));
        } else {
            task.push_text_artifact("multi-art", "Result", "multi-turn result");
            task.complete();
        }
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("Pausing E2E Agent", "1.0.0")
            .description("Pauses at INPUT_REQUIRED for multi-turn tests")
            .url("http://localhost", "JSONRPC", "1.0")
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .streaming(true)
            .build()
            .unwrap()
    }
}

// =========================================================
// Server helper
// =========================================================

/// Start a real TCP server and return its base URL.
/// Server runs in a background task and shuts down when the returned guard is dropped.
async fn start_server(executor: impl AgentExecutor + 'static) -> String {
    let storage = InMemoryA2aStorage::new();
    let server = turul_a2a::server::A2aServer::builder()
        .executor(executor)
        .storage(storage)
        .build()
        .unwrap();

    let listener = turul_rt::net::Net::current()
        .expect("a runtime")
        .bind(([127, 0, 0, 1], 0).into())
        .await
        .expect("bind");
    let server = server.serve(listener).expect("serve");
    let addr = server.local_addr();
    tokio::spawn(async move {
        let mut server = server;
        panic!("the server stopped: {}", server.failed().await);
    });

    let url = format!("http://{addr}");
    common::wait_http_ready(&url).await;
    url
}

/// Start a server with API key auth.
async fn start_server_with_api_key(
    executor: impl AgentExecutor + 'static,
    expected_key: &str,
) -> String {
    use turul_a2a_auth::ApiKeyMiddleware;

    struct StaticKeyLookup {
        key: String,
    }

    #[async_trait::async_trait]
    impl turul_a2a_auth::ApiKeyLookup for StaticKeyLookup {
        async fn lookup(&self, key: &str) -> Option<String> {
            if key == self.key {
                Some("test-owner".into())
            } else {
                None
            }
        }
    }

    let storage = InMemoryA2aStorage::new();
    let auth = ApiKeyMiddleware::new(
        Arc::new(StaticKeyLookup {
            key: expected_key.to_string(),
        }),
        "X-API-Key",
    );

    let server = turul_a2a::server::A2aServer::builder()
        .executor(executor)
        .storage(storage)
        .middleware(Arc::new(auth))
        .build()
        .unwrap();

    let listener = turul_rt::net::Net::current()
        .expect("a runtime")
        .bind(([127, 0, 0, 1], 0).into())
        .await
        .expect("bind");
    let server = server.serve(listener).expect("serve");
    let addr = server.local_addr();
    tokio::spawn(async move {
        let mut server = server;
        panic!("the server stopped: {}", server.failed().await);
    });

    let url = format!("http://{addr}");
    common::wait_http_ready(&url).await;
    url
}

fn send_request(id: &str, text: &str) -> turul_a2a_proto::SendMessageRequest {
    turul_a2a_proto::SendMessageRequest {
        message: Some(turul_a2a_proto::Message {
            message_id: id.into(),
            role: turul_a2a_proto::Role::User.into(),
            parts: vec![turul_a2a_proto::Part {
                content: Some(turul_a2a_proto::part::Content::Text(text.into())),
                metadata: None,
                filename: String::new(),
                media_type: String::new(),
            }],
            ..Default::default()
        }),
        configuration: None,
        metadata: None,
        tenant: String::new(),
    }
}

fn send_request_with_task(
    id: &str,
    text: &str,
    task_id: &str,
) -> turul_a2a_proto::SendMessageRequest {
    let mut req = send_request(id, text);
    if let Some(ref mut msg) = req.message {
        msg.task_id = task_id.into();
    }
    req
}

// =========================================================
// Path A: Real TCP E2E tests
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_discover_agent_card() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::discover(&url, http()).await.unwrap();
    let card = client.agent_card().unwrap();
    assert_eq!(card.name, "TCP E2E Agent");
    assert!(!card.supported_interfaces.is_empty());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_send_message_creates_task() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    let resp = client
        .send_message(send_request("tcp-send-1", "hello"))
        .await
        .unwrap();

    // Response should contain a task
    let task = resp.into_task().expect("Expected Task payload");
    assert!(!task.id().is_empty());
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::Completed
    );
    assert!(!task.artifacts().is_empty());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_get_task_after_send() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    let resp = client
        .send_message(send_request("tcp-get-1", "create"))
        .await
        .unwrap();
    let task_id = resp.task().expect("Expected Task").id().to_string();

    // Get with no history limit
    let task = client.get_task(&task_id, None).await.unwrap();
    assert_eq!(task.id(), task_id);
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::Completed
    );

    // Get with history_length=0 should omit history
    let task = client.get_task(&task_id, Some(0)).await.unwrap();
    assert!(task.history().is_empty());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_get_task_not_found() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    let err = client.get_task("nonexistent", None).await.unwrap_err();
    assert_eq!(err.status(), Some(404));
    assert_eq!(err.reason(), Some("TASK_NOT_FOUND"));
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_cancel_completed_task() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    let resp = client
        .send_message(send_request("tcp-cancel-1", "complete"))
        .await
        .unwrap();
    let task_id = resp.task().expect("Expected Task").id().to_string();

    let err = client.cancel_task(&task_id).await.unwrap_err();
    assert_eq!(err.status(), Some(400));
    assert_eq!(err.reason(), Some("TASK_NOT_CANCELABLE"));
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_list_tasks_empty() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    let resp = client
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
    assert!(resp.tasks.is_empty());
    assert_eq!(resp.total_size, 0);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_list_tasks_pagination() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    // Create 5 tasks
    for i in 0..5 {
        client
            .send_message(send_request(&format!("tcp-list-{i}"), "task"))
            .await
            .unwrap();
    }

    // Paginate with page_size=2
    let mut all_ids = Vec::new();
    let mut page_token = None;
    loop {
        let resp = client
            .list_tasks(&ListTasksParams {
                page_size: Some(2),
                page_token: page_token.clone(),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(resp.total_size, 5);
        all_ids.extend(resp.tasks.iter().map(|t| t.id().to_string()));

        if resp.next_page_token.is_empty() {
            break;
        }
        page_token = Some(resp.next_page_token);
    }

    assert_eq!(all_ids.len(), 5);
    // No duplicates
    let unique: std::collections::HashSet<_> = all_ids.iter().collect();
    assert_eq!(unique.len(), 5);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_multi_turn_continuation() {
    let url = start_server(PausingExecutor).await;
    let client = A2aClient::new(&url, http());

    // First send: pauses at INPUT_REQUIRED
    let resp = client
        .send_message(send_request("tcp-multi-1", "start"))
        .await
        .unwrap();
    let task = resp.task().expect("Expected Task");
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::InputRequired
    );
    let task_id = task.id().to_string();

    // Second send with same task_id: completes
    let resp = client
        .send_message(send_request_with_task("tcp-multi-2", "continue", &task_id))
        .await
        .unwrap();

    let task = resp.task().expect("Expected Task");
    assert_eq!(task.id(), task_id);
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::Completed
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_tenant_isolation() {
    let url = start_server(CompletingExecutor).await;
    let client_alpha = A2aClient::new(&url, http()).with_tenant("alpha");
    let client_beta = A2aClient::new(&url, http()).with_tenant("beta");
    let client_default = A2aClient::new(&url, http());

    // Create task under alpha
    let resp = client_alpha
        .send_message(send_request("tcp-tenant-1", "alpha task"))
        .await
        .unwrap();
    let task_id = resp.task().expect("Expected Task").id().to_string();

    // Alpha can see it
    let task = client_alpha.get_task(&task_id, None).await.unwrap();
    assert_eq!(task.id(), task_id);

    // Beta cannot see it
    let err = client_beta.get_task(&task_id, None).await.unwrap_err();
    assert_eq!(err.status(), Some(404));

    // Default tenant cannot see it
    let err = client_default.get_task(&task_id, None).await.unwrap_err();
    assert_eq!(err.status(), Some(404));

    // Alpha list has 1, default has 0
    let alpha_list = client_alpha
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
    assert_eq!(alpha_list.total_size, 1);

    let default_list = client_default
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
    assert_eq!(default_list.total_size, 0);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_api_key_auth_accepted() {
    let url = start_server_with_api_key(CompletingExecutor, "test-secret").await;
    let client = A2aClient::new(&url, http()).with_auth(ClientAuth::ApiKey {
        header: "X-API-Key".into(),
        key: "test-secret".into(),
    });

    let resp = client
        .send_message(send_request("tcp-auth-1", "authed"))
        .await
        .unwrap();
    let task = resp.task().expect("Expected Task");
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::Completed
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_api_key_auth_rejected() {
    let url = start_server_with_api_key(CompletingExecutor, "test-secret").await;
    let client = A2aClient::new(&url, http()); // No auth

    let err = client
        .send_message(send_request("tcp-auth-2", "no auth"))
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(401));
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_error_envelope_format() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    // Any error — 404 from get_task
    let err = client.get_task("missing", None).await.unwrap_err();
    match err {
        A2aClientError::A2aError {
            status,
            message,
            reason,
        } => {
            assert_eq!(status, 404);
            assert!(!message.is_empty());
            assert_eq!(reason.as_deref(), Some("TASK_NOT_FOUND"));
        }
        other => panic!("Expected A2aError, got: {other}"),
    }
}

// =========================================================
// Streaming tests
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_send_streaming_message() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    let request = MessageBuilder::new().text("stream me").build();
    let mut stream = client.send_streaming_message(request).await.unwrap();

    // The stream must end on its own after the terminal event.
    let mut events = Vec::new();
    while let Some(result) = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("stream closes after the terminal event")
    {
        events.push(result.unwrap());
    }

    assert!(!events.is_empty(), "Should receive streaming events");

    // A2A §3.1.2: the stream begins with the Task object, exactly once.
    assert!(
        matches!(events[0].event, StreamEvent::Task(_)),
        "first item is the Task snapshot"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.event, StreamEvent::Task(_)))
            .count(),
        1
    );

    // Should see terminal event via typed enum
    let has_completed = events.iter().any(|e| {
        matches!(&e.event, StreamEvent::StatusUpdate { status, .. }
            if status.get("state").and_then(|s| s.as_str()) == Some("TASK_STATE_COMPLETED"))
    });
    assert!(has_completed, "Stream should include COMPLETED event");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_subscribe_to_non_terminal_task() {
    let url = start_server(PausingExecutor).await;
    let client = A2aClient::new(&url, http());

    // Create a task that pauses at INPUT_REQUIRED
    let request = MessageBuilder::new().text("pause").build();
    let resp = client.send_message(request).await.unwrap();
    let task_id = resp.task().expect("Expected Task").id().to_string();

    // Subscribe — should get Task snapshot as first event
    let mut stream = client.subscribe_to_task(&task_id).await.unwrap();

    // Collect first event (Task snapshot)
    let first = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;

    match first {
        Ok(Some(Ok(event))) => match event.event {
            StreamEvent::Task(task) => assert_eq!(
                task.status().and_then(|s| s.state().ok()),
                Some(TaskState::InputRequired)
            ),
            other => panic!("First event should be Task snapshot, got: {other:?}"),
        },
        Ok(Some(Err(e))) => panic!("Stream error: {e}"),
        Ok(None) => panic!("Stream ended without events"),
        Err(_) => panic!("Timeout waiting for first event"),
    }

    // INPUT_REQUIRED ends the stream right after the snapshot.
    let next = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .expect("stream closes after the INPUT_REQUIRED snapshot");
    assert!(next.is_none(), "nothing follows the snapshot, got {next:?}");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_subscribe_terminal_task_returns_error() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    // Create and complete a task
    let request = MessageBuilder::new().text("complete").build();
    let resp = client.send_message(request).await.unwrap();
    let task_id = resp.task().expect("Expected Task").id().to_string();

    // Subscribe to terminal task — UnsupportedOperationError
    match client.subscribe_to_task(&task_id).await {
        Err(err) => {
            assert_eq!(
                err.status(),
                Some(400),
                "Terminal subscribe should return 400"
            );
            assert_eq!(err.reason(), Some("UNSUPPORTED_OPERATION"));
        }
        Ok(_) => panic!("Subscribe to terminal task should return error"),
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn e2e_tcp_message_builder_ergonomics() {
    let url = start_server(CompletingExecutor).await;
    let client = A2aClient::new(&url, http());

    // MessageBuilder hides proto nesting
    let request = MessageBuilder::new().text("hello from builder").build();

    let resp = client.send_message(request).await.unwrap();
    let task = resp.task().expect("Expected Task");
    assert!(!task.id().is_empty());
}

// =========================================================
// CancelTask aborts an executor that ignores the token
// =========================================================

/// Ignores the cancellation token. Holds a drop probe so the test can
/// observe the executor future being aborted.
struct IgnoresCancelExecutor {
    probe: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait::async_trait]
impl AgentExecutor for IgnoresCancelExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        _msg: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), A2aError> {
        let _probe_held_in_future = self.probe.lock().unwrap().take();
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("Ignores Cancel Agent", "1.0.0")
            .description("Never observes the cancellation token")
            .url("http://localhost", "JSONRPC", "1.0")
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .build()
            .unwrap()
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn cancel_task_over_http_aborts_executor_ignoring_token() {
    let (probe_tx, probe_rx) = tokio::sync::oneshot::channel::<()>();
    let server = turul_a2a::server::A2aServer::builder()
        .executor(IgnoresCancelExecutor {
            probe: std::sync::Mutex::new(Some(probe_rx)),
        })
        .storage(InMemoryA2aStorage::new())
        .cancel_handler_grace(Duration::from_millis(300))
        .cancel_abort_grace(Duration::from_millis(300))
        .build()
        .unwrap();
    let listener = turul_rt::net::Net::current()
        .expect("a runtime")
        .bind(([127, 0, 0, 1], 0).into())
        .await
        .expect("bind");
    let server = server.serve(listener).expect("serve");
    let base = format!("http://{}", server.local_addr());
    let serving = tokio::spawn(async move {
        let mut server = server;
        server.failed().await
    });
    common::wait_http_ready(&base).await;

    let http = reqwest::Client::new();
    let sent: serde_json::Value = http
        .post(format!("{base}/message:send"))
        .header("A2A-Version", "1.0")
        .json(&serde_json::json!({
            "message": {
                "messageId": "m-ignore-cancel",
                "role": "ROLE_USER",
                "parts": [{"text": "work"}],
            },
            "configuration": {"returnImmediately": true},
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let task_id = sent["task"]["id"].as_str().expect("task id").to_string();

    let resp = http
        .post(format!("{base}/tasks/{task_id}:cancel"))
        .header("A2A-Version", "1.0")
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let task: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(task["status"]["state"], "TASK_STATE_CANCELED");

    let mut probe_tx = probe_tx;
    tokio::time::timeout(Duration::from_secs(5), probe_tx.closed())
        .await
        .expect("executor future was never dropped after the grace window");

    serving.abort();
    let _ = serving.await;
}
