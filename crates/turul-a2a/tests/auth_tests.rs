//! Router auth integration tests.
//!
//! Proves auth middleware runs at transport level before handlers / JSON-RPC dispatch.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use common::Oneshot as _;
use http::Request;
use turul_http::Body;

use turul_a2a::error::A2aError;
use turul_a2a::executor::AgentExecutor;
use turul_a2a::middleware::{
    A2aMiddleware, AuthIdentity, MiddlewareError, MiddlewareStack, RequestContext,
};
use turul_a2a::router::AppState;
use turul_a2a::storage::InMemoryA2aStorage;
use turul_a2a::streaming::TaskEventBroker;
use turul_a2a_types::{Message, Task};

// =========================================================
// Test executor
// =========================================================

struct TestExecutor;

#[async_trait]
impl AgentExecutor for TestExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        _msg: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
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
            name: "Auth Test Agent".into(),
            description: "Agent for auth tests".into(),
            supported_interfaces: vec![turul_a2a_proto::AgentInterface {
                url: "http://localhost".into(),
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

    /// The description reports the claims the card was built for, so
    /// tests can see what the transport handed over.
    fn extended_agent_card(
        &self,
        claims: Option<&serde_json::Value>,
    ) -> Option<turul_a2a_proto::AgentCard> {
        Some(turul_a2a_proto::AgentCard {
            name: "Auth Test Agent (Extended)".into(),
            description: format!(
                "claims: {}",
                claims.map_or("none".to_string(), |c| c.to_string())
            ),
            supported_interfaces: vec![],
            provider: None,
            version: "1.0.0".into(),
            documentation_url: None,
            capabilities: None,
            security_schemes: HashMap::new(),
            security_requirements: vec![],
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: vec![],
            signatures: vec![],
            icon_url: None,
        })
    }
}

// =========================================================
// Test middleware: accepts requests with X-Test-Auth header
// =========================================================

struct TestAuthMiddleware;

#[async_trait]
impl A2aMiddleware for TestAuthMiddleware {
    async fn before_request(&self, ctx: &mut RequestContext) -> Result<(), MiddlewareError> {
        let auth_value = ctx
            .headers
            .get("x-test-auth")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        match auth_value {
            Some(owner) if !owner.is_empty() => {
                ctx.identity = AuthIdentity::Authenticated {
                    owner,
                    claims: Some(serde_json::json!({"test": true})),
                };
                Ok(())
            }
            _ => Err(MiddlewareError::HttpChallenge(
                turul_a2a::middleware::AuthFailureKind::InvalidToken,
            )),
        }
    }
}

// =========================================================
// State builders
// =========================================================

fn state_no_auth() -> AppState {
    let s = InMemoryA2aStorage::new();
    AppState {
        executor: Arc::new(TestExecutor),
        task_storage: Arc::new(s.clone()),
        push_storage: Arc::new(s.clone()),
        event_broker: TaskEventBroker::new(),
        middleware_stack: Arc::new(MiddlewareStack::new(vec![])),
        runtime_config: turul_a2a::server::RuntimeConfig::default(),
        in_flight: std::sync::Arc::new(turul_a2a::server::in_flight::InFlightRegistry::new()),
        cancellation_supervisor: std::sync::Arc::new(turul_a2a::storage::InMemoryA2aStorage::new()),
        event_store: Arc::new(s.clone()),
        atomic_store: Arc::new(s),
        push_delivery_store: None,
        push_dispatcher: None,
        service: common::service(),
        durable_executor_queue: None,
    }
}

fn state_with_auth() -> AppState {
    let s = InMemoryA2aStorage::new();
    AppState {
        executor: Arc::new(TestExecutor),
        task_storage: Arc::new(s.clone()),
        push_storage: Arc::new(s.clone()),
        event_store: Arc::new(s.clone()),
        atomic_store: Arc::new(s),
        event_broker: TaskEventBroker::new(),
        middleware_stack: Arc::new(MiddlewareStack::new(vec![Arc::new(TestAuthMiddleware)])),
        runtime_config: turul_a2a::server::RuntimeConfig::default(),
        in_flight: std::sync::Arc::new(turul_a2a::server::in_flight::InFlightRegistry::new()),
        cancellation_supervisor: std::sync::Arc::new(turul_a2a::storage::InMemoryA2aStorage::new()),
        push_delivery_store: None,
        push_dispatcher: None,
        service: common::service(),
        durable_executor_queue: None,
    }
}

fn send_body(id: &str) -> String {
    serde_json::json!({"message":{"messageId":id,"role":"ROLE_USER","parts":[{"text":"hello"}]}})
        .to_string()
}

fn jrpc_body(method: &str, id: i64) -> String {
    serde_json::json!({"jsonrpc":"2.0","method":method,"params":{},"id":id}).to_string()
}

async fn response(router: turul_a2a::A2aHandler, req: Request<Body>) -> (u16, Vec<u8>) {
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let body = resp.into_body().collect(usize::MAX).await.unwrap().to_vec();
    (status, body)
}

async fn json_response(
    router: turul_a2a::A2aHandler,
    req: Request<Body>,
) -> (u16, serde_json::Value) {
    let (status, body) = response(router, req).await;
    let json = serde_json::from_slice(&body).unwrap_or_default();
    (status, json)
}

async fn response_with_headers(
    router: turul_a2a::A2aHandler,
    req: Request<Body>,
) -> (u16, http::HeaderMap, serde_json::Value) {
    let resp = router.oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect(usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&body).unwrap_or_default();
    (status, headers, json)
}

// =========================================================
// No middleware = backward compatible anonymous access
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn no_middleware_allows_all_requests() {
    let router = turul_a2a::A2aHandler::new(state_no_auth());

    // /message:send works without auth
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body("no-auth")))
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 200, "No middleware should allow all requests");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn no_middleware_jsonrpc_works() {
    let router = turul_a2a::A2aHandler::new(state_no_auth());
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(jrpc_body("ListTasks", 1)))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    assert!(body.get("error").is_none());
}

// =========================================================
// TODO: Tests below require the Tower auth layer wired into the
// router before they can execute. They document the expected
// contract and fail until that wiring lands.
// =========================================================

// Placeholder tests that document the contract.
// These test the EXPECTED behavior once the Tower layer exists.
// Mark as ignored until the layer is wired.

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn auth_middleware_rejects_unauthenticated_http() {
    let router = turul_a2a::A2aHandler::new(state_with_auth());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body("no-auth")))
        .unwrap();
    let (status, _headers, body) = response_with_headers(router, req).await;
    assert_eq!(status, 401, "Unauthenticated should return 401");
    assert_auth_body(&body, "INVALID_TOKEN");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn auth_middleware_rejects_unauthenticated_jsonrpc() {
    let router = turul_a2a::A2aHandler::new(state_with_auth());
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(jrpc_body("ListTasks", 1)))
        .unwrap();
    let (status, _, body) = response_with_headers(router, req).await;
    assert_eq!(status, 401, "JSON-RPC without auth should get HTTP 401");
    assert_jsonrpc_auth_error(&body, -32040, "INVALID_TOKEN");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_auth_failure_is_application_json_whatever_the_accept() {
    let router = turul_a2a::A2aHandler::new(state_with_auth());
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("accept", "application/a2a+json")
        .header("a2a-version", "1.0")
        .body(Body::from(jrpc_body("ListTasks", 1)))
        .unwrap();
    let (_, headers, _) = response_with_headers(router, req).await;
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
}

/// Under `compat-v03` the root path `/` is a JSON-RPC endpoint, so a v0.3
/// auth failure there is a JSON-RPC error labelled `application/json`.
#[cfg(feature = "compat-v03")]
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn v03_root_jsonrpc_auth_failure_is_jsonrpc_envelope() {
    let router = turul_a2a::A2aHandler::new(state_with_auth());
    let req = Request::post("/")
        .header("content-type", "application/json")
        .body(Body::from(jrpc_body("tasks/get", 1)))
        .unwrap();
    let (status, headers, body) = response_with_headers(router, req).await;
    assert_eq!(status, 401);
    assert_jsonrpc_auth_error(&body, -32040, "INVALID_TOKEN");
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn well_known_agent_card_excluded_from_auth() {
    let router = turul_a2a::A2aHandler::new(state_with_auth());
    let req = Request::get("/.well-known/agent-card.json")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(
        status, 200,
        "Agent card should be public even with auth configured"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn extended_agent_card_requires_authenticated_identity() {
    let state = state_with_auth();

    // Without auth → 401
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get("/extendedAgentCard")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 401, "Extended card without auth should return 401");

    // With auth → 200 (gated on is_authenticated, not claims)
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get("/extendedAgentCard")
        .header("x-test-auth", "any-user")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200, "Extended card with auth should return 200");
    assert!(body.get("name").is_some());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn extended_agent_card_served_to_claims_less_api_key_identity() {
    // API-key auth authenticates without JWT claims; the extended card is
    // gated on authentication, not on the presence of claims.
    let mut keys = HashMap::new();
    keys.insert("key-1".to_string(), "api-owner".to_string());
    let api_key = turul_a2a_auth::ApiKeyMiddleware::new(
        Arc::new(turul_a2a_auth::StaticApiKeyLookup::new(keys)),
        "X-API-Key",
    );
    let mut state = state_no_auth();
    state.middleware_stack = Arc::new(MiddlewareStack::new(vec![Arc::new(api_key)]));

    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get("/extendedAgentCard")
        .header("x-api-key", "key-1")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200, "claims-less authenticated caller: {body}");
    assert_eq!(body["name"], "Auth Test Agent (Extended)");
    assert_eq!(body["description"], "claims: none");

    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get("/extendedAgentCard")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = response_with_headers(router, req).await;
    assert_eq!(status, 401);
    assert_auth_body(&body, "MISSING_CREDENTIAL");
}

/// The executor builds the extended card for the authenticated caller:
/// it receives the claims the auth middleware established, on HTTP and
/// JSON-RPC alike.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn extended_agent_card_receives_caller_claims_http_and_jsonrpc() {
    let expected = format!("claims: {}", serde_json::json!({"test": true}));

    let req = Request::get("/extendedAgentCard")
        .header("x-test-auth", "user-1")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, body) = json_response(turul_a2a::A2aHandler::new(state_with_auth()), req).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["description"], expected, "HTTP: {body}");

    let req = Request::post("/jsonrpc")
        .header("x-test-auth", "user-1")
        .header("a2a-version", "1.0")
        .header("content-type", "application/json")
        .body(Body::from(jrpc_body("GetExtendedAgentCard", 9)))
        .unwrap();
    let (status, body) = json_response(turul_a2a::A2aHandler::new(state_with_auth()), req).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["description"], expected, "JSON-RPC: {body}");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn authenticated_owner_flows_to_storage() {
    let state = state_with_auth();

    // Send message with X-Test-Auth: user-123
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("x-test-auth", "user-123")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body("auth-flow")))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    let task_id = body["task"]["id"].as_str().unwrap();

    // Same user can see the task
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/tasks/{task_id}"))
        .header("x-test-auth", "user-123")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 200, "Owner should see their own task");

    // Different user cannot see it
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get(format!("/tasks/{task_id}"))
        .header("x-test-auth", "user-456")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 404, "Different owner should not see the task");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn jsonrpc_unauthenticated_is_http_401_with_a_jsonrpc_error() {
    let router = turul_a2a::A2aHandler::new(state_with_auth());
    let req = Request::post("/jsonrpc")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .body(Body::from(jrpc_body("GetTask", 99)))
        .unwrap();
    let (status, _, body) = response_with_headers(router, req).await;
    // A2A: auth failures on JSON-RPC are a "JSON-RPC custom error"; the
    // HTTP status and challenge still apply.
    assert_eq!(status, 401);
    assert_jsonrpc_auth_error(&body, -32040, "INVALID_TOKEN");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn tenant_plus_auth_scoped_together() {
    let state = state_with_auth();

    // Create task under tenant "acme" with user-a
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/acme/message:send")
        .header("content-type", "application/json")
        .header("x-test-auth", "user-a")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body("tenant-auth")))
        .unwrap();
    let (status, body) = json_response(router, req).await;
    assert_eq!(status, 200);
    let task_id = body["task"]["id"].as_str().unwrap();

    // user-a under acme can see it
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/acme/tasks/{task_id}"))
        .header("x-test-auth", "user-a")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 200, "Correct tenant + owner should work");

    // user-b under acme cannot see it (wrong owner)
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::get(format!("/acme/tasks/{task_id}"))
        .header("x-test-auth", "user-b")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 404, "Wrong owner under correct tenant should 404");

    // user-a under different tenant cannot see it (wrong tenant)
    let router = turul_a2a::A2aHandler::new(state);
    let req = Request::get(format!("/other/tasks/{task_id}"))
        .header("x-test-auth", "user-a")
        .header("a2a-version", "1.0")
        .body(Body::empty())
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 404, "Correct owner under wrong tenant should 404");
}

// =========================================================
// Push config owner isolation
// =========================================================

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn push_config_owner_isolation() {
    let state = state_with_auth();

    // user-a creates a task
    let router = turul_a2a::A2aHandler::new(state.clone());
    let req = Request::post("/message:send")
        .header("content-type", "application/json")
        .header("x-test-auth", "user-a")
        .header("a2a-version", "1.0")
        .body(Body::from(send_body("pc-owner")))
        .unwrap();
    let (_, body) = json_response(router, req).await;
    let task_id = body["task"]["id"].as_str().unwrap();

    // user-a creates a push config on their task
    let router = turul_a2a::A2aHandler::new(state.clone());
    let config_body = serde_json::json!({
        "taskId": task_id,
        "url": "https://example.com/hook"
    })
    .to_string();
    let req = Request::post(format!("/tasks/{task_id}/pushNotificationConfigs"))
        .header("content-type", "application/json")
        .header("x-test-auth", "user-a")
        .header("a2a-version", "1.0")
        .body(Body::from(config_body))
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(status, 200, "Owner should create push config on own task");

    // user-b cannot create push config on user-a's task
    let router = turul_a2a::A2aHandler::new(state.clone());
    let config_body2 = serde_json::json!({
        "taskId": task_id,
        "url": "https://evil.com/hook"
    })
    .to_string();
    let req = Request::post(format!("/tasks/{task_id}/pushNotificationConfigs"))
        .header("content-type", "application/json")
        .header("x-test-auth", "user-b")
        .header("a2a-version", "1.0")
        .body(Body::from(config_body2))
        .unwrap();
    let (status, _) = json_response(router, req).await;
    assert_eq!(
        status, 404,
        "Non-owner should not create push config on another user's task"
    );
}

/// An HTTP+JSON auth failure body: a code, a human-readable message, and
/// the stable kind as the `ErrorInfo` reason in the turul auth domain.
fn assert_auth_body(body: &serde_json::Value, kind: &str) {
    assert!(body["error"]["code"].is_u64(), "code: {body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "message: {body}"
    );
    assert_eq!(
        body["error"]["details"][0]["reason"], kind,
        "reason: {body}"
    );
    assert_eq!(
        body["error"]["details"][0]["domain"], "turul-a2a",
        "domain: {body}"
    );
}

/// A JSON-RPC auth failure envelope with the turul custom code, a message,
/// and the stable kind as the `ErrorInfo` reason.
fn assert_jsonrpc_auth_error(body: &serde_json::Value, code: i64, kind: &str) {
    assert_eq!(body["jsonrpc"], "2.0", "{body}");
    assert_eq!(body["error"]["code"], code, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "{body}"
    );
    assert_eq!(body["error"]["data"][0]["reason"], kind, "{body}");
}
