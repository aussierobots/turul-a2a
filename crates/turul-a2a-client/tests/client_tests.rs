//! Client integration tests with wiremock mock server.
#![cfg(not(target_arch = "wasm32"))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::StreamExt;
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use turul_a2a_client::{
    A2aClient, A2aClientError, ClientAuth, HttpClient, HttpError, ListTasksParams,
};
use turul_http::{BodyError, TcpConnector, hyper::Client};
use turul_rt::net::Net;

/// Runs each of these tests on the native and on the Tokio backend.
macro_rules! on_both_backends {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            #[turul_rt::test(runtime = turul_rt_native::Runtime)]
            async fn native() {
                super::$name().await;
            }

            #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
            async fn tokio() {
                super::$name().await;
            }
        }
    )*};
}

fn http() -> Arc<dyn HttpClient> {
    let connector = TcpConnector::new(Net::current().unwrap());
    Arc::new(Client::builder().connector(connector).build().unwrap())
}

// =========================================================
// Discovery
// =========================================================

async fn discover_fetches_agent_card() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/agent-card.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "Test Agent",
            "description": "A test agent",
            "version": "1.0.0",
            "supportedInterfaces": [{"url": server.uri(), "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}],
            "capabilities": {"streaming": false},
            "defaultInputModes": ["text/plain"],
            "defaultOutputModes": ["text/plain"],
            "skills": []
        })))
        .mount(&server)
        .await;

    let client = A2aClient::discover(server.uri(), http()).await.unwrap();
    let card = client.agent_card().unwrap();
    assert_eq!(card.name, "Test Agent");
}

async fn discover_handles_server_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/agent-card.json"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let result = A2aClient::discover(server.uri(), http()).await;
    assert!(result.is_err());
}

// =========================================================
// SendMessage — returns SendMessageResponse, not raw Task
// =========================================================

async fn send_message_returns_send_message_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/message:send"))
        .and(header("a2a-version", "1.0"))
        .and(header("content-type", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task": {
                "id": "task-1",
                "status": {"state": "TASK_STATE_COMPLETED"},
                "history": [],
                "artifacts": []
            }
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let request = turul_a2a_proto::SendMessageRequest {
        tenant: String::new(),
        message: Some(turul_a2a_proto::Message {
            message_id: "m-1".into(),
            role: turul_a2a_proto::Role::User.into(),
            parts: vec![turul_a2a_proto::Part {
                content: Some(turul_a2a_proto::part::Content::Text("hello".into())),
                metadata: None,
                filename: String::new(),
                media_type: String::new(),
            }],
            context_id: String::new(),
            task_id: String::new(),
            metadata: None,
            extensions: vec![],
            reference_task_ids: vec![],
        }),
        configuration: None,
        metadata: None,
    };

    let response = client.send_message(request).await.unwrap();
    let task = response.into_task().expect("Expected Task");
    assert_eq!(task.id(), "task-1");
}

// =========================================================
// GetTask
// =========================================================

async fn get_task_returns_task() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks/task-42"))
        .and(header("a2a-version", "1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "task-42",
            "status": {"state": "TASK_STATE_WORKING"},
            "history": [],
            "artifacts": []
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let task = client.get_task("task-42", None).await.unwrap();
    assert_eq!(task.id(), "task-42");
}

async fn get_task_not_found_returns_a2a_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks/nonexistent"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "message": "Task not found",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "TASK_NOT_FOUND",
                    "domain": "a2a-protocol.org"
                }]
            }
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let err = client.get_task("nonexistent", None).await.unwrap_err();
    assert_eq!(err.status(), Some(404));
    assert_eq!(err.reason(), Some("TASK_NOT_FOUND"));
}

async fn error_reason_comes_from_the_error_info_detail_only() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-1"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "message": "Task not found",
                "details": [
                    {"@type": "type.googleapis.com/google.rpc.RetryInfo", "reason": "NOT_IT"},
                    {
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "TASK_NOT_FOUND",
                        "domain": "a2a-protocol.org"
                    }
                ]
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-2"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "message": "Task not found",
                "details": [{"reason": "UNTYPED", "domain": "a2a-protocol.org"}]
            }
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let err = client.get_task("t-1", None).await.unwrap_err();
    assert_eq!(err.reason(), Some("TASK_NOT_FOUND"));
    let err = client.get_task("t-2", None).await.unwrap_err();
    assert_eq!(err.status(), Some(404));
    assert_eq!(
        err.reason(),
        None,
        "a detail without the ErrorInfo @type is not an ErrorInfo"
    );
}

// =========================================================
// CancelTask — TaskNotCancelable error parsing
// =========================================================

async fn cancel_terminal_task_returns_task_not_cancelable_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tasks/completed-task:cancel"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "code": 400,
                "message": "Task not cancelable",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "TASK_NOT_CANCELABLE",
                    "domain": "a2a-protocol.org"
                }]
            }
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let err = client.cancel_task("completed-task").await.unwrap_err();
    assert_eq!(err.status(), Some(400));
    assert_eq!(err.reason(), Some("TASK_NOT_CANCELABLE"));
}

// =========================================================
// ListTasks — pagination
// =========================================================

async fn list_tasks_with_pagination() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .and(header("a2a-version", "1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tasks": [{"id": "t-1", "status": {"state": "TASK_STATE_COMPLETED"}}],
            "nextPageToken": "token-2",
            "pageSize": 10,
            "totalSize": 25
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let response = client
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
    assert_eq!(response.tasks.len(), 1);
    assert_eq!(response.next_page_token, "token-2");
    assert_eq!(response.total_size, 25);
}

// =========================================================
// Auth — Bearer token sent
// =========================================================

async fn bearer_auth_sends_authorization_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .and(header("authorization", "Bearer my-jwt-token"))
        .and(header("a2a-version", "1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tasks": [], "nextPageToken": "", "pageSize": 50, "totalSize": 0
        })))
        .mount(&server)
        .await;

    let client =
        A2aClient::new(server.uri(), http()).with_auth(ClientAuth::Bearer("my-jwt-token".into()));
    client
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
}

async fn api_key_auth_sends_custom_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .and(header("x-api-key", "secret-key"))
        .and(header("a2a-version", "1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tasks": [], "nextPageToken": "", "pageSize": 50, "totalSize": 0
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http()).with_auth(ClientAuth::ApiKey {
        header: "X-API-Key".into(),
        key: "secret-key".into(),
    });
    client
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
}

// =========================================================
// Tenant prefixing
// =========================================================

async fn tenant_prefix_applied_to_routes() {
    let server = MockServer::start().await;
    // Expect the tenant-prefixed path
    Mock::given(method("GET"))
        .and(path("/acme/tasks"))
        .and(header("a2a-version", "1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tasks": [], "nextPageToken": "", "pageSize": 50, "totalSize": 0
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http()).with_tenant("acme");
    client
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
}

async fn tenant_prefix_on_send_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/my-tenant/message:send"))
        .and(header("a2a-version", "1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task": {"id": "t-1", "status": {"state": "TASK_STATE_COMPLETED"}}
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http()).with_tenant("my-tenant");
    let request = turul_a2a_proto::SendMessageRequest {
        tenant: String::new(),
        message: Some(turul_a2a_proto::Message {
            message_id: "m-t".into(),
            role: turul_a2a_proto::Role::User.into(),
            parts: vec![],
            context_id: String::new(),
            task_id: String::new(),
            metadata: None,
            extensions: vec![],
            reference_task_ids: vec![],
        }),
        configuration: None,
        metadata: None,
    };
    client.send_message(request).await.unwrap();
}

// =========================================================
// A2A-Version header always sent
// =========================================================

async fn a2a_version_header_sent_on_all_requests() {
    let server = MockServer::start().await;
    // This mock only matches if a2a-version is present
    Mock::given(method("GET"))
        .and(path("/tasks/check-version"))
        .and(header("a2a-version", "1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "check-version",
            "status": {"state": "TASK_STATE_WORKING"}
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    client.get_task("check-version", None).await.unwrap();
}

// =========================================================
// MessageBuilder — wrapper part methods
// =========================================================

#[test]
fn message_builder_data_produces_valid_request() {
    use turul_a2a_client::MessageBuilder;

    let request = MessageBuilder::new().data(json!({"key": "value"})).build();

    let msg = request.message.unwrap();
    assert_eq!(msg.parts.len(), 1);
    // Data part should have structured data content
    assert!(msg.parts[0].content.is_some());
}

#[test]
fn message_builder_part_accepts_wrapper_part() {
    use turul_a2a_client::MessageBuilder;
    use turul_a2a_types::Part;

    let request = MessageBuilder::new()
        .part(Part::text("hello"))
        .part(Part::url("https://example.com", "text/html"))
        .build();

    let msg = request.message.unwrap();
    assert_eq!(msg.parts.len(), 2);
}

#[test]
fn message_builder_parts_accepts_iterator() {
    use turul_a2a_client::MessageBuilder;
    use turul_a2a_types::Part;

    let parts = vec![Part::text("one"), Part::text("two"), Part::text("three")];

    let request = MessageBuilder::new().parts(parts).build();

    let msg = request.message.unwrap();
    assert_eq!(msg.parts.len(), 3);
}

#[test]
fn message_builder_mixed_methods() {
    use turul_a2a_client::MessageBuilder;
    use turul_a2a_types::Part;

    let request = MessageBuilder::new()
        .text("plain text")
        .data(json!({"structured": true}))
        .part(Part::raw(vec![1, 2, 3], "application/octet-stream"))
        .build();

    let msg = request.message.unwrap();
    assert_eq!(msg.parts.len(), 3);
}

// =========================================================
// Response helpers
// =========================================================

#[test]
fn send_response_extracts_wrapper_task() {
    use turul_a2a_client::response::SendResponse;

    let proto_resp = turul_a2a_proto::SendMessageResponse {
        payload: Some(turul_a2a_proto::send_message_response::Payload::Task(
            turul_a2a_proto::Task {
                id: "task-1".into(),
                context_id: "ctx-1".into(),
                status: Some(turul_a2a_proto::TaskStatus {
                    state: turul_a2a_proto::TaskState::Completed.into(),
                    message: None,
                    timestamp: None,
                }),
                ..Default::default()
            },
        )),
    };

    let resp = SendResponse::try_from(proto_resp).unwrap();
    assert!(resp.is_task());
    let task = resp.into_task().unwrap();
    assert_eq!(task.id(), "task-1");
}

#[test]
fn send_response_task_accessor() {
    use turul_a2a_client::response::SendResponse;

    let proto_resp = turul_a2a_proto::SendMessageResponse {
        payload: Some(turul_a2a_proto::send_message_response::Payload::Task(
            turul_a2a_proto::Task {
                id: "task-2".into(),
                status: Some(turul_a2a_proto::TaskStatus {
                    state: turul_a2a_proto::TaskState::Completed.into(),
                    message: None,
                    timestamp: None,
                }),
                ..Default::default()
            },
        )),
    };

    let resp = SendResponse::try_from(proto_resp).unwrap();
    assert_eq!(resp.task().unwrap().id(), "task-2");
}

#[test]
fn send_response_message_variant() {
    use turul_a2a_client::response::SendResponse;

    let proto_resp = turul_a2a_proto::SendMessageResponse {
        payload: Some(turul_a2a_proto::send_message_response::Payload::Message(
            turul_a2a_proto::Message {
                role: turul_a2a_proto::Role::Agent.into(),
                ..Default::default()
            },
        )),
    };

    let resp = SendResponse::try_from(proto_resp).unwrap();
    assert!(!resp.is_task());
    assert!(resp.task().is_none());
    assert!(resp.message().is_some());
}

#[test]
fn artifact_text_extracts_text_from_task() {
    use turul_a2a_client::response;
    use turul_a2a_types::{Task, TaskState, TaskStatus};

    let mut task = Task::new("t-1", TaskStatus::new(TaskState::Completed));
    task.push_text_artifact("a-1", "Result", "hello world");

    let text = response::artifact_text(&task);
    assert_eq!(text, "hello world");
}

// =========================================================
// Request shape — every request kind, recorded by the mock server
// =========================================================

fn query_pairs(req: &wiremock::Request) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = req
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.sort();
    pairs
}

fn push_config_json(task_id: &str, id: &str) -> serde_json::Value {
    json!({"id": id, "taskId": task_id, "url": "https://hook.example/cb", "token": "tok"})
}

fn hello() -> turul_a2a_proto::SendMessageRequest {
    turul_a2a_client::MessageBuilder::new().text("hi").build()
}

async fn a2a_version_header_sent_on_every_request_kind() {
    let server = MockServer::start().await;
    let task = json!({"id": "t-1", "status": {"state": "TASK_STATE_WORKING"}});
    Mock::given(method("POST"))
        .and(path("/message:send"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"task": task})))
        .mount(&server)
        .await;
    for stream_path in ["/message:stream", "/tasks/t-1:subscribe"] {
        Mock::given(path(stream_path))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(""),
            )
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/tasks/t-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(task.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/tasks/t-1:cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(task.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tasks": [], "nextPageToken": "", "pageSize": 50, "totalSize": 0
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/tasks/t-1/pushNotificationConfigs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(push_config_json("t-1", "c-1")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-1/pushNotificationConfigs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"configs": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-1/pushNotificationConfigs/c-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(push_config_json("t-1", "c-1")))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/tasks/t-1/pushNotificationConfigs/c-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/extendedAgentCard"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"name": "x"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/agent-card.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"name": "x"})))
        .mount(&server)
        .await;

    let client = A2aClient::discover(server.uri(), http()).await.unwrap();
    client.send_message(hello()).await.unwrap();
    client.send_streaming_message_raw(hello()).await.unwrap();
    client.get_task("t-1", None).await.unwrap();
    client.cancel_task("t-1").await.unwrap();
    client
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
    client.subscribe_to_task_raw("t-1").await.unwrap();
    client
        .create_push_config("t-1", "https://hook.example/cb", "tok")
        .await
        .unwrap();
    client.get_push_config("t-1", "c-1").await.unwrap();
    client.list_push_configs("t-1", None, None).await.unwrap();
    client.delete_push_config("t-1", "c-1").await.unwrap();
    client.fetch_extended_agent_card().await.unwrap();

    let received = server.received_requests().await.unwrap();
    assert_eq!(
        received.len(),
        12,
        "discovery plus one request per client call"
    );
    for req in &received {
        assert_eq!(
            req.headers.get("a2a-version").and_then(|v| v.to_str().ok()),
            Some("1.0"),
            "{} {} must carry A2A-Version",
            req.method,
            req.url.path()
        );
    }
}

async fn list_tasks_sends_every_param_as_camel_case_query() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tasks": [], "nextPageToken": "", "pageSize": 7, "totalSize": 0
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let params = ListTasksParams {
        context_id: Some("ctx-1".into()),
        status: Some("TASK_STATE_WORKING".into()),
        page_size: Some(7),
        page_token: Some("cursor-2".into()),
        history_length: Some(3),
        include_artifacts: Some(true),
    };
    client.list_tasks(&params).await.unwrap();

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let mut expected: Vec<(String, String)> = [
        ("contextId", "ctx-1"),
        ("status", "TASK_STATE_WORKING"),
        ("pageSize", "7"),
        ("pageToken", "cursor-2"),
        ("historyLength", "3"),
        ("includeArtifacts", "true"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    expected.sort();
    assert_eq!(query_pairs(&received[0]), expected);
}

async fn list_tasks_default_params_send_no_query() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tasks": [], "nextPageToken": "", "pageSize": 50, "totalSize": 0
        })))
        .mount(&server)
        .await;
    A2aClient::new(server.uri(), http())
        .list_tasks(&ListTasksParams::default())
        .await
        .unwrap();
    let received = server.received_requests().await.unwrap();
    assert_eq!(received[0].url.query(), None);
}

async fn task_and_config_ids_are_percent_encoded_in_paths() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(push_config_json("a b", "c/d")))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http()).with_tenant("ten ant");
    client.get_push_config("a b/c?d#e", "c/d%").await.unwrap();

    let received = server.received_requests().await.unwrap();
    assert_eq!(
        received[0].url.path(),
        "/ten%20ant/tasks/a%20b%2Fc%3Fd%23e/pushNotificationConfigs/c%2Fd%25"
    );
    assert_eq!(received[0].url.query(), None);
}

async fn create_push_config_posts_config_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tasks/t-9/pushNotificationConfigs"))
        .and(header("content-type", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(push_config_json("t-9", "cfg-1")))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let created = client
        .create_push_config("t-9", "https://hook.example/cb", "tok")
        .await
        .unwrap();
    assert_eq!(created.id(), "cfg-1");
    assert_eq!(created.task_id(), "t-9");

    let received = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(body["taskId"], "t-9");
    assert_eq!(body["url"], "https://hook.example/cb");
    assert_eq!(body["token"], "tok");
}

async fn list_push_configs_sends_page_params_and_reads_next_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-9/pushNotificationConfigs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "configs": [push_config_json("t-9", "cfg-1")],
            "nextPageToken": "next-2"
        })))
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let page = client
        .list_push_configs("t-9", Some(1), Some("page-1"))
        .await
        .unwrap();
    assert_eq!(page.configs.len(), 1);
    assert_eq!(page.configs[0].id(), "cfg-1");
    assert_eq!(page.next_page_token.as_deref(), Some("next-2"));

    let received = server.received_requests().await.unwrap();
    assert_eq!(
        query_pairs(&received[0]),
        vec![
            ("pageSize".to_string(), "1".to_string()),
            ("pageToken".to_string(), "page-1".to_string()),
        ]
    );
}

async fn list_push_configs_last_page_has_no_next_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-9/pushNotificationConfigs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "configs": [], "nextPageToken": ""
        })))
        .mount(&server)
        .await;
    let page = A2aClient::new(server.uri(), http())
        .list_push_configs("t-9", None, None)
        .await
        .unwrap();
    assert!(page.configs.is_empty());
    assert_eq!(page.next_page_token, None);
}

async fn get_and_delete_push_config_use_item_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-9/pushNotificationConfigs/cfg-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(push_config_json("t-9", "cfg-1")))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/tasks/t-9/pushNotificationConfigs/cfg-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let client = A2aClient::new(server.uri(), http());
    let cfg = client.get_push_config("t-9", "cfg-1").await.unwrap();
    assert_eq!(cfg.id(), "cfg-1");
    assert_eq!(cfg.url(), "https://hook.example/cb");
    client.delete_push_config("t-9", "cfg-1").await.unwrap();
}

async fn push_config_error_surfaces_reason() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tasks/t-9/pushNotificationConfigs/missing"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "status": "NOT_FOUND",
                "message": "Task not found",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "TASK_NOT_FOUND",
                    "domain": "a2a-protocol.org"
                }]
            }
        })))
        .mount(&server)
        .await;
    let err = A2aClient::new(server.uri(), http())
        .get_push_config("t-9", "missing")
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(404));
    assert_eq!(err.reason(), Some("TASK_NOT_FOUND"));
}

// =========================================================
// Limits, timeouts and connections, against servers written by hand
// =========================================================

/// Reads one request, which has no body. Returns whether there was one.
fn read_request(stream: &mut TcpStream) -> bool {
    let (mut head, mut byte) = (Vec::new(), [0]);
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return false,
        }
    }
    true
}

/// Answers one request with `parts`, each after its delay, then holds the connection until the client closes it.
fn serve_parts(parts: Vec<(Duration, String)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream);
        for (delay, part) in parts {
            std::thread::sleep(delay);
            if stream.write_all(part.as_bytes()).is_err() {
                return;
            }
        }
        read_request(&mut stream);
    });
    url
}

const EVENT_STREAM: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";

fn soon(part: impl Into<String>) -> (Duration, String) {
    (Duration::ZERO, part.into())
}

async fn a_reply_larger_than_the_limit_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(2048)))
        .mount(&server)
        .await;
    let error = A2aClient::new(server.uri(), http())
        .with_max_response_bytes(1024)
        .get_task("t-1", None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            A2aClientError::Request(HttpError::Body(BodyError::TooLarge { limit: 1024 }))
        ),
        "{error:?}"
    );
}

async fn a_server_that_never_answers_times_out() {
    let error = A2aClient::new(serve_parts(vec![]), http())
        .with_timeout(Some(Duration::from_millis(50)))
        .get_task("t-1", None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, A2aClientError::Request(HttpError::Timeout)),
        "{error:?}"
    );
}

async fn a_body_that_stalls_times_out() {
    let head = "HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n{";
    let error = A2aClient::new(serve_parts(vec![soon(head)]), http())
        .with_timeout(Some(Duration::from_millis(50)))
        .get_task("t-1", None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, A2aClientError::Request(HttpError::Timeout)),
        "{error:?}"
    );
}

async fn an_error_whose_body_stalls_keeps_its_status() {
    let head = "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 10\r\n\r\n{";
    let error = A2aClient::new(serve_parts(vec![soon(head)]), http())
        .with_timeout(Some(Duration::from_millis(50)))
        .get_task("t-1", None)
        .await
        .unwrap_err();
    assert_eq!(error.status(), Some(503));
}

async fn a_stream_outlives_the_timeout() {
    let url = serve_parts(vec![
        soon(EVENT_STREAM),
        soon("data: 1\n\n"),
        (Duration::from_millis(150), "data: 2\n\n".into()),
    ]);
    let mut events = A2aClient::new(url, http())
        .with_timeout(Some(Duration::from_millis(50)))
        .subscribe_to_task_raw("t-1")
        .await
        .unwrap();
    assert_eq!(events.next().await.unwrap().unwrap().data, json!(1));
    assert_eq!(events.next().await.unwrap().unwrap().data, json!(2));
}

async fn a_two_mebibyte_event_arrives_whole() {
    let text = "x".repeat(2 << 20);
    let url = serve_parts(vec![
        soon(EVENT_STREAM),
        soon(format!("data: \"{text}\"\n\n")),
    ]);
    let mut events = A2aClient::new(url, http())
        .subscribe_to_task_raw("t-1")
        .await
        .unwrap();
    assert_eq!(events.next().await.unwrap().unwrap().data, json!(text));
}

async fn two_clients_share_one_connection_pool() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            count.fetch_add(1, Ordering::SeqCst);
            let mut stream = stream.unwrap();
            std::thread::spawn(move || {
                while read_request(&mut stream) {
                    let answer = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}";
                    if stream.write_all(answer.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    let http = http();
    for tenant in ["alpha", "beta"] {
        let client = A2aClient::new(url.as_str(), Arc::clone(&http)).with_tenant(tenant);
        client.get_task_proto("t-1", None).await.unwrap();
        client.delete_push_config("t-1", "c-1").await.unwrap();
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

async fn a_credential_no_header_can_carry_is_refused() {
    let error = A2aClient::new("http://127.0.0.1:1", http())
        .with_auth(ClientAuth::Bearer("two\nlines".into()))
        .get_task("t-1", None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, A2aClientError::Request(HttpError::InvalidRequest(_))),
        "{error:?}"
    );
}

/// A transport that must not be reached.
struct Never;
impl HttpClient for Never {
    fn send(
        &self,
        _: turul_http::Request<turul_http::Body>,
        _: turul_http::SendOptions,
    ) -> turul_rt::BoxFuture<'static, Result<turul_http::Response<turul_http::Body>, HttpError>>
    {
        panic!("nothing may be sent")
    }
}

#[test]
fn a_timeout_outside_a_runtime_is_an_error() {
    let client = A2aClient::new("http://127.0.0.1:1", Arc::new(Never));
    let error = futures::executor::block_on(client.get_task("t-1", None)).unwrap_err();
    assert!(
        matches!(error, A2aClientError::Request(HttpError::InvalidRequest(_))),
        "{error:?}"
    );
}

/// A transport that answers every request with `Cancelled`.
struct Refusing;
impl HttpClient for Refusing {
    fn send(
        &self,
        _: turul_http::Request<turul_http::Body>,
        _: turul_http::SendOptions,
    ) -> turul_rt::BoxFuture<'static, Result<turul_http::Response<turul_http::Body>, HttpError>>
    {
        Box::pin(async { Err(HttpError::Cancelled) })
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_client_made_on_a_runtime_times_calls_from_a_task_that_has_none() {
    let client = A2aClient::new("http://127.0.0.1:1", Arc::new(Refusing));
    let error = std::thread::spawn(move || {
        futures::executor::block_on(client.get_task("t-1", None)).unwrap_err()
    })
    .join()
    .unwrap();
    assert!(
        matches!(error, A2aClientError::Request(HttpError::Cancelled)),
        "{error:?}"
    );
}

#[test]
fn a_client_prints_no_credential() {
    let client = A2aClient::new("http://a.example", Arc::new(Never))
        .with_auth(ClientAuth::Bearer("hidden".into()));
    assert!(!format!("{client:?}").contains("hidden"));
}

#[test]
fn a_client_prints_no_password_from_its_base_url() {
    let client = A2aClient::new("http://user:hidden@a.example", Arc::new(Never));
    let printed = format!("{client:?}");
    assert!(!printed.contains("hidden"), "{printed}");
    assert!(printed.contains("a.example"), "{printed}");
}

async fn a_base_url_with_credentials_is_refused() {
    let error = A2aClient::new("http://user:pass@127.0.0.1:1", Arc::new(Never))
        .get_task("t-1", None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, A2aClientError::Request(HttpError::InvalidRequest(_))),
        "{error:?}"
    );
}

async fn a_timeout_beyond_the_clock_bounds_nothing() {
    let error = A2aClient::new("http://127.0.0.1:1", http())
        .with_timeout(Some(Duration::MAX))
        .get_task("t-1", None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, A2aClientError::Request(HttpError::Connect(_))),
        "{error:?}"
    );
}

on_both_backends!(
    discover_fetches_agent_card,
    discover_handles_server_error,
    send_message_returns_send_message_response,
    get_task_returns_task,
    get_task_not_found_returns_a2a_error,
    error_reason_comes_from_the_error_info_detail_only,
    cancel_terminal_task_returns_task_not_cancelable_error,
    list_tasks_with_pagination,
    bearer_auth_sends_authorization_header,
    api_key_auth_sends_custom_header,
    tenant_prefix_applied_to_routes,
    tenant_prefix_on_send_message,
    a2a_version_header_sent_on_all_requests,
    a2a_version_header_sent_on_every_request_kind,
    list_tasks_sends_every_param_as_camel_case_query,
    list_tasks_default_params_send_no_query,
    task_and_config_ids_are_percent_encoded_in_paths,
    create_push_config_posts_config_body,
    list_push_configs_sends_page_params_and_reads_next_token,
    list_push_configs_last_page_has_no_next_token,
    get_and_delete_push_config_use_item_path,
    push_config_error_surfaces_reason,
    a_reply_larger_than_the_limit_is_an_error,
    a_server_that_never_answers_times_out,
    a_body_that_stalls_times_out,
    an_error_whose_body_stalls_keeps_its_status,
    a_stream_outlives_the_timeout,
    a_two_mebibyte_event_arrives_whole,
    two_clients_share_one_connection_pool,
    a_credential_no_header_can_carry_is_refused,
    a_base_url_with_credentials_is_refused,
    a_timeout_beyond_the_clock_bounds_nothing,
);

#[cfg(feature = "grpc")]
#[turul_rt::test(runtime = turul_rt_native::Runtime)]
async fn the_grpc_client_on_the_native_backend_is_refused() {
    let refused = turul_a2a_client::grpc::A2aGrpcClient::connect("http://127.0.0.1:1").await;
    let error = refused.err().expect("refused").to_string();
    assert!(error.contains("Tokio backend"), "{error}");
}
