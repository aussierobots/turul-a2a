//! Server-level dispatcher integration tests.
//!
//! Unlike `push_delivery_integration.rs`, which exercises
//! `PushDeliveryWorker::deliver` in isolation, these tests stand up a
//! real `A2aServer` router, register push configs through the HTTP
//! CRUD surface, drive a task to a terminal state through normal
//! transport paths, and assert wiremock receives the dispatched POST
//! with the correct payload.
//!
//! These tests close the wiring contract that takes durable commit
//! events → per-config fan-out → outbound HTTP POST.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use common::Oneshot as _;
use http::{Method, Request, StatusCode};
use tokio::sync::Notify;
use turul_http::Body;

use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::server::A2aServer;
use turul_a2a::storage::{A2aAtomicStore, A2aTaskStorage, InMemoryA2aStorage};
use turul_a2a::streaming::StreamEvent;
use turul_a2a_types::{Message, Task, TaskState, TaskStatus};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Executor that does nothing; required because `A2aServer::builder()`
/// demands one even when the tests never drive a message:send.
struct DummyExecutor;

#[async_trait]
impl AgentExecutor for DummyExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        _msg: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        Ok(())
    }
    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        push_and_streaming_card()
    }
}

/// Executor whose card advertises push notification support.
struct PushCapableExecutor;

#[async_trait]
impl AgentExecutor for PushCapableExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        _msg: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        Ok(())
    }
    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            capabilities: Some(turul_a2a_proto::AgentCapabilities {
                push_notifications: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

/// Register a push config through the HTTP CRUD surface; panics unless
/// the server accepts it.
async fn create_push_config(
    router: &turul_a2a::A2aHandler,
    task_id: &str,
    config_id: &str,
    url: &str,
) {
    let body = serde_json::json!({ "id": config_id, "taskId": task_id, "url": url });
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/tasks/{task_id}/pushNotificationConfigs"))
        .header("content-type", "application/json")
        .header("A2A-Version", "1.0")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert!(
        resp.status().is_success(),
        "create push config: {}",
        resp.status()
    );
}

/// Cancel a task through the HTTP surface; panics unless it succeeds.
async fn cancel_task(router: &turul_a2a::A2aHandler, task_id: &str) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/tasks/{task_id}:cancel"))
        .header("A2A-Version", "1.0")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "cancel must succeed");
}

/// Wait until wiremock has recorded `expected` requests (polling up to
/// `deadline`), then hold a quiet window and assert the count is still
/// exactly `expected` — a duplicate POST arriving late fails the test.
/// Push deliveries run on spawned tokio tasks, so callers need this
/// grace window after the triggering HTTP call returns.
async fn await_exactly_n_requests(
    server: &MockServer,
    expected: usize,
    deadline: Duration,
) -> Vec<wiremock::Request> {
    const QUIET_WINDOW: Duration = Duration::from_millis(200);
    let start = Instant::now();
    loop {
        let reqs = server
            .received_requests()
            .await
            .expect("wiremock must have recording enabled");
        if reqs.len() >= expected {
            break;
        }
        if start.elapsed() >= deadline {
            panic!(
                "timed out waiting for {expected} wiremock request(s); got {}",
                reqs.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(QUIET_WINDOW).await;
    let reqs = server
        .received_requests()
        .await
        .expect("wiremock must have recording enabled");
    assert_eq!(reqs.len(), expected, "unexpected extra webhook POSTs");
    reqs
}

/// Header value as a string, or `None` when absent / non-ASCII.
fn header<'a>(req: &'a wiremock::Request, name: &str) -> Option<&'a str> {
    req.headers.get(name).and_then(|v| v.to_str().ok())
}

/// Assert the webhook body is a `StreamResponse` carrying only `task`
/// (A2A v1.0.1 §4.3.3) with the A2A media type, its status timestamp in
/// the proto3 JSON form (RFC 3339 with "Z"), and return that task.
fn posted_task(req: &wiremock::Request) -> serde_json::Value {
    assert_eq!(
        header(req, "content-type"),
        Some("application/a2a+json"),
        "webhook Content-Type must be the A2A media type"
    );
    let body: serde_json::Value = serde_json::from_slice(&req.body).expect("JSON body");
    let members: Vec<&String> = body.as_object().expect("object body").keys().collect();
    assert_eq!(
        members,
        vec!["task"],
        "push body must be a StreamResponse with exactly one member, `task`"
    );
    let ts = body["task"]["status"]["timestamp"]
        .as_str()
        .expect("the pushed task carries its status timestamp");
    assert!(
        ts.ends_with('Z'),
        "status timestamp must be Z-normalised: {ts}"
    );
    body["task"].clone()
}

/// Seed a task into shared storage in WORKING state, so the cancel
/// handler's grace-expiry path has something to force-commit.
async fn seed_working_task(storage: &InMemoryA2aStorage, task_id: &str) {
    let task = Task::new(task_id, TaskStatus::new(TaskState::Submitted))
        .with_context_id("ctx-server-push-dispatch");

    let submitted = StreamEvent::StatusUpdate {
        status_update: turul_a2a::streaming::StatusUpdatePayload {
            task_id: task_id.into(),
            context_id: "ctx-server-push-dispatch".into(),
            status: serde_json::to_value(TaskStatus::new(TaskState::Submitted)).unwrap(),
        },
    };
    let working_task = storage
        .create_task_with_events("", "anonymous", task, vec![submitted])
        .await
        .expect("create_task_with_events")
        .0;

    let working = StreamEvent::StatusUpdate {
        status_update: turul_a2a::streaming::StatusUpdatePayload {
            task_id: task_id.into(),
            context_id: "ctx-server-push-dispatch".into(),
            status: serde_json::to_value(TaskStatus::new(TaskState::Working)).unwrap(),
        },
    };
    storage
        .update_task_status_with_events(
            "",
            task_id,
            "anonymous",
            TaskStatus::new(TaskState::Working),
            vec![working],
        )
        .await
        .expect("update_task_status_with_events working");

    let _ = working_task; // suppress unused-binding lint on the intermediate snapshot
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn framework_cancel_triggers_push_delivery_with_canceled_state() {
    // --- Wiremock: expect exactly one POST on the cancel terminal --
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock)
        .await;

    // --- Server with short cancel grace + insecure-URL bypass -----
    // `cancel_handler_grace(50ms)` keeps the test quick; in real
    // deployments the default 5s grace is plenty. The wiremock URL
    // resolves to 127.0.0.1, which the SSRF guard would reject
    // without `allow_insecure_push_urls(true)`.
    let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
    let server = A2aServer::builder()
        .executor(DummyExecutor)
        .storage(storage.clone())
        .push_delivery_store(storage.clone(), common::push_transport())
        .allow_insecure_push_urls(true)
        .cancel_handler_grace(Duration::from_millis(50))
        .cancel_handler_poll_interval(Duration::from_millis(10))
        .push_max_attempts(1)
        .push_backoff_cap(Duration::from_millis(10))
        .push_claim_expiry(Duration::from_secs(5))
        .build()
        .expect("server build");
    let router = server.handler();

    // --- Seed a WORKING task directly in storage ------------------
    let task_id = "task-server-push-cancel";
    seed_working_task(&storage, task_id).await;

    // --- Register push config via the HTTP CRUD surface -----------
    let webhook_url = format!("{}/hook", mock.uri());
    let config_body = serde_json::json!({
        "id": "cfg-server-test",
        "taskId": task_id,
        "url": webhook_url,
        "token": "srv-token",
        "authentication": {
            "scheme": "Bearer",
            "credentials": "srv-cred",
        },
    });

    let create_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/tasks/{task_id}/pushNotificationConfigs"))
        .header("content-type", "application/json")
        .header("A2A-Version", "1.0")
        .body(Body::from(config_body.to_string()))
        .unwrap();
    let create_resp = router.clone().oneshot(create_req).await.unwrap();
    let status = create_resp.status();
    let body_bytes = create_resp.into_body().collect(usize::MAX).await.unwrap();
    let body_str = String::from_utf8_lossy(&body_bytes);
    assert!(
        status.is_success(),
        "push config create failed: {status} body={body_str}"
    );

    // --- Drive the task to CANCELED via :cancel (framework-committed)
    // Nothing is in-flight on this instance, so the cancel handler
    // writes the marker, polls grace (50ms), and force-commits
    // CANCELED via the atomic store — the framework-committed
    // terminal path that push delivery must fan out from.
    let cancel_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/tasks/{task_id}:cancel"))
        .header("A2A-Version", "1.0")
        .body(Body::empty())
        .unwrap();
    let cancel_resp = router.clone().oneshot(cancel_req).await.unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK, "cancel must succeed");
    let cancel_body = cancel_resp.into_body().collect(usize::MAX).await.unwrap();
    let cancel_json: serde_json::Value = serde_json::from_slice(&cancel_body).unwrap();
    assert_eq!(
        cancel_json["status"]["state"].as_str(),
        Some("TASK_STATE_CANCELED"),
        "cancel response body must carry the terminal state"
    );

    // --- Await the dispatched POST --------------------------------
    let reqs = await_exactly_n_requests(&mock, 1, Duration::from_secs(3)).await;

    let posted = posted_task(&reqs[0]);
    assert_eq!(
        posted["id"].as_str(),
        Some(task_id),
        "POST body must identify the task"
    );
    assert_eq!(
        posted["status"]["state"].as_str(),
        Some("TASK_STATE_CANCELED"),
        "POST body must carry the final terminal state"
    );

    // Headers: Authorization + X-Turul-Push-Token populated from config.
    assert_eq!(
        header(&reqs[0], "authorization"),
        Some("Bearer srv-cred"),
        "Authorization header must be the config scheme and credentials"
    );
    assert_eq!(
        header(&reqs[0], "x-turul-push-token"),
        Some("srv-token"),
        "X-Turul-Push-Token header must carry the config token"
    );

    // Drop order matters: MockServer::drop() verifies `.expect(1)`.
    drop(mock);
}

// ---------------------------------------------------------------------------
// Dispatcher paginates through push configs.
//
// The storage trait exposes pagination on `list_configs`; the
// dispatcher must walk the whole chain, not just the backend default
// page size. Proved here with a `TinyPageStorage` that forces
// page_size=1 regardless of the requested size, so the pagination
// path is exercised deterministically without standing up N>50
// configs.
// ---------------------------------------------------------------------------

/// Storage wrapper that intercepts `list_configs` to force
/// page_size=1 pagination. Delegates every other trait method to the
/// inner in-memory store.
struct TinyPageStorage {
    inner: Arc<InMemoryA2aStorage>,
}

#[async_trait]
impl turul_a2a::storage::A2aPushNotificationStorage for TinyPageStorage {
    fn backend_name(&self) -> &'static str {
        turul_a2a::storage::A2aPushNotificationStorage::backend_name(&*self.inner)
    }
    async fn create_config(
        &self,
        tenant: &str,
        config: turul_a2a_proto::TaskPushNotificationConfig,
    ) -> Result<turul_a2a_proto::TaskPushNotificationConfig, turul_a2a::storage::A2aStorageError>
    {
        self.inner.create_config(tenant, config).await
    }
    async fn get_config(
        &self,
        tenant: &str,
        task_id: &str,
        config_id: &str,
    ) -> Result<
        Option<turul_a2a_proto::TaskPushNotificationConfig>,
        turul_a2a::storage::A2aStorageError,
    > {
        self.inner.get_config(tenant, task_id, config_id).await
    }
    async fn list_configs(
        &self,
        tenant: &str,
        task_id: &str,
        page_token: Option<&str>,
        _page_size: Option<i32>,
    ) -> Result<turul_a2a::storage::PushConfigListPage, turul_a2a::storage::A2aStorageError> {
        // Force page_size=1 so the dispatcher must traverse the full
        // chain to see every config.
        self.inner
            .list_configs(tenant, task_id, page_token, Some(1))
            .await
    }
    async fn delete_config(
        &self,
        tenant: &str,
        task_id: &str,
        config_id: &str,
    ) -> Result<(), turul_a2a::storage::A2aStorageError> {
        self.inner.delete_config(tenant, task_id, config_id).await
    }
    async fn list_configs_eligible_at_event(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
        page_token: Option<&str>,
        _page_size: Option<i32>,
    ) -> Result<turul_a2a::storage::PushConfigListPage, turul_a2a::storage::A2aStorageError> {
        // Force page_size=1 on the eligibility path too, so the
        // dispatcher-pagination regression test exercises multi-page
        // traversal through the `list_configs_eligible_at_event` API.
        self.inner
            .list_configs_eligible_at_event(tenant, task_id, event_sequence, page_token, Some(1))
            .await
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn dispatcher_paginates_through_all_push_configs() {
    // Exactly 3 configs, each pointing at the same wiremock. With the
    // fix the dispatcher walks all three pages and issues three POSTs;
    // before the fix it would stop after page 1 (one POST) and the
    // `.expect(3)` assertion on drop would fail.
    const EXPECTED_CONFIGS: usize = 3;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(EXPECTED_CONFIGS as u64)
        .mount(&mock)
        .await;

    let inner = Arc::new(InMemoryA2aStorage::new().with_push_dispatch_enabled(true));

    // Manually wire an AppState via the builder's `.storage()` for
    // task/event/atomic/supervisor, but override `.push_storage()`
    // with the paginating wrapper. Same-backend requirement still
    // holds — the wrapper's `backend_name()` forwards to inner.
    let server = A2aServer::builder()
        .executor(DummyExecutor)
        .task_storage((*inner).clone())
        .event_store((*inner).clone())
        .atomic_store((*inner).clone())
        .cancellation_supervisor((*inner).clone())
        .push_delivery_store((*inner).clone(), common::push_transport())
        .push_storage(TinyPageStorage {
            inner: inner.clone(),
        })
        .allow_insecure_push_urls(true)
        .cancel_handler_grace(Duration::from_millis(50))
        .cancel_handler_poll_interval(Duration::from_millis(10))
        .push_max_attempts(1)
        .push_backoff_cap(Duration::from_millis(10))
        .push_claim_expiry(Duration::from_secs(5))
        .build()
        .expect("server build");
    let router = server.handler();

    // Seed a WORKING task directly so the :cancel path takes the
    // grace-expiry → force-commit branch.
    let task_id = "task-pagination";
    seed_working_task(&inner, task_id).await;

    // Register EXPECTED_CONFIGS configs through the router so they
    // pass CRUD validation (URL parse, task ownership). Different
    // config_ids ensure the dispatcher produces distinct claims.
    let webhook = format!("{}/hook", mock.uri());
    for i in 0..EXPECTED_CONFIGS {
        let body = serde_json::json!({
            "id": format!("cfg-{i}"),
            "taskId": task_id,
            "url": webhook,
            "authentication": {"scheme": "Bearer", "credentials": "c"},
        });
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/tasks/{task_id}/pushNotificationConfigs"))
                    .header("content-type", "application/json")
                    .header("A2A-Version", "1.0")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_success(), "cfg-{i} create");
    }

    // Drive framework-committed CANCELED through :cancel → dispatcher
    // fans out to all configs.
    let cancel_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/tasks/{task_id}:cancel"))
                .header("A2A-Version", "1.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK, "cancel must succeed");

    // Every config receives exactly one POST (spawned per-config tasks).
    let reqs = await_exactly_n_requests(&mock, EXPECTED_CONFIGS, Duration::from_secs(3)).await;
    for req in &reqs {
        assert_eq!(posted_task(req)["id"].as_str(), Some(task_id));
    }

    drop(mock);
}

// ---------------------------------------------------------------------------
// push-config create rejects unparseable URL.
//
// The create-time URL-parse check gives operators an immediate 400
// when the webhook URL is malformed. Without it the dispatcher would
// silently skip bad configs at delivery time with no failed-delivery
// row — a config typo stays invisible until someone notices
// notifications aren't arriving.
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn push_config_create_rejects_unparseable_url() {
    let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
    let server = A2aServer::builder()
        .executor(DummyExecutor)
        .storage(storage.clone())
        .push_delivery_store(storage.clone(), common::push_transport())
        .allow_insecure_push_urls(true)
        .build()
        .expect("server build");
    let router = server.handler();

    let task_id = "task-bad-url";
    seed_working_task(&storage, task_id).await;

    // Malformed URL string — neither scheme nor host.
    let bad_body = serde_json::json!({
        "id": "cfg-bad-url",
        "taskId": task_id,
        "url": "not a url at all",
        "authentication": {"scheme": "Bearer", "credentials": "c"},
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/tasks/{task_id}/pushNotificationConfigs"))
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(Body::from(bad_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "unparseable URL must be rejected at create, not deferred to dispatch"
    );

    // Empty URL also rejected.
    let empty_body = serde_json::json!({
        "id": "cfg-empty-url",
        "taskId": task_id,
        "url": "",
        "authentication": {"scheme": "Bearer", "credentials": "c"},
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/tasks/{task_id}/pushNotificationConfigs"))
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(Body::from(empty_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// Executor that blocks on a notify, then completes via the sink.
/// This mirrors the real-world "long-running task" shape: the HTTP
/// caller doesn't block, the test registers a push config while the
/// task is WORKING, and only then unblocks the executor.
struct GatedExecutor {
    gate: Arc<Notify>,
}

#[async_trait]
impl AgentExecutor for GatedExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        _msg: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        self.gate.notified().await;
        ctx.events
            .complete(Some(Message::new(
                "m-done",
                turul_a2a_types::Role::Agent,
                vec![turul_a2a_types::Part::text("done")],
            )))
            .await
            .map(|_| ())
    }
    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        push_and_streaming_card()
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn executor_completion_triggers_push_delivery_with_completed_state() {
    // --- Wiremock: expect exactly one POST for the terminal event -
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock)
        .await;

    // --- Server with gated executor -------------------------------
    let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
    let gate = Arc::new(Notify::new());
    let server = A2aServer::builder()
        .executor(GatedExecutor { gate: gate.clone() })
        .storage(storage.clone())
        .push_delivery_store(storage.clone(), common::push_transport())
        .allow_insecure_push_urls(true)
        .push_max_attempts(1)
        .push_backoff_cap(Duration::from_millis(10))
        .push_claim_expiry(Duration::from_secs(5))
        .build()
        .expect("server build");
    let router = server.handler();

    // --- Send a non-blocking message so the executor spawns and parks
    let send_body = serde_json::json!({
        "message": {
            "messageId": "m-1",
            "role": "ROLE_USER",
            "parts": [{"text": "hello"}],
        }
    });
    let router_send = router.clone();
    let send_handle = tokio::spawn(async move {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/message:stream")
            .header("content-type", "application/json")
            .header("A2A-Version", "1.0")
            .header("accept", "text/event-stream")
            .body(Body::from(send_body.to_string()))
            .unwrap();
        let resp = router_send.oneshot(req).await.unwrap();
        // Drain the streaming body so the send completes; content is
        // incidental to this test — we only care that the executor ran.
        let _ = resp.into_body().collect(usize::MAX).await.unwrap();
    });

    // --- Wait until exactly one task is registered as WORKING -----
    let task_id = {
        let start = Instant::now();
        loop {
            let filter = turul_a2a::storage::TaskFilter {
                tenant: Some(String::new()),
                owner: Some("anonymous".into()),
                status: Some(turul_a2a_types::TaskState::Working),
                ..Default::default()
            };
            if let Some(tid) = storage
                .list_tasks(filter)
                .await
                .ok()
                .and_then(|page| page.tasks.into_iter().next())
                .map(|t| t.as_proto().id.clone())
            {
                break tid;
            }
            if start.elapsed() > Duration::from_secs(2) {
                panic!("executor did not reach WORKING within 2s");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    // --- Register push config BEFORE the executor completes -------
    let webhook_url = format!("{}/hook", mock.uri());
    let config_body = serde_json::json!({
        "id": "cfg-executor-test",
        "taskId": task_id,
        "url": webhook_url,
        "token": "exec-token",
        "authentication": {
            "scheme": "Bearer",
            "credentials": "exec-cred",
        },
    });
    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/tasks/{task_id}/pushNotificationConfigs"))
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(Body::from(config_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(create_resp.status().is_success(), "push config create");

    // --- Unblock the executor; it commits COMPLETED through the sink
    gate.notify_one();
    let _ = send_handle.await;

    // --- Await the dispatched POST --------------------------------
    let reqs = await_exactly_n_requests(&mock, 1, Duration::from_secs(3)).await;
    let posted = posted_task(&reqs[0]);
    assert_eq!(posted["id"].as_str(), Some(task_id.as_str()));
    assert_eq!(
        posted["status"]["state"].as_str(),
        Some("TASK_STATE_COMPLETED"),
        "executor COMPLETED path must dispatch the terminal status"
    );

    drop(mock);
}

// ---------------------------------------------------------------------------
// Several configs on one task: each receives its own POST carrying its
// own credentials.
// ---------------------------------------------------------------------------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn each_config_receives_its_own_post_with_its_own_auth() {
    let mock = MockServer::start().await;
    for name in ["a", "b", "c"] {
        Mock::given(method("POST"))
            .and(path(format!("/hook-{name}")))
            .and(wiremock::matchers::header(
                "authorization",
                format!("Bearer cred-{name}").as_str(),
            ))
            .and(wiremock::matchers::header(
                "x-turul-push-token",
                format!("token-{name}").as_str(),
            ))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;
    }

    let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
    let server = A2aServer::builder()
        .executor(DummyExecutor)
        .storage(storage.clone())
        .push_delivery_store(storage.clone(), common::push_transport())
        .allow_insecure_push_urls(true)
        .cancel_handler_grace(Duration::from_millis(50))
        .cancel_handler_poll_interval(Duration::from_millis(10))
        .push_max_attempts(1)
        .push_backoff_cap(Duration::from_millis(10))
        .push_claim_expiry(Duration::from_secs(5))
        .build()
        .expect("server build");
    let router = server.handler();

    let task_id = "task-distinct-auth";
    seed_working_task(&storage, task_id).await;
    for name in ["a", "b", "c"] {
        let body = serde_json::json!({
            "id": format!("cfg-{name}"),
            "taskId": task_id,
            "url": format!("{}/hook-{name}", mock.uri()),
            "token": format!("token-{name}"),
            "authentication": {"scheme": "Bearer", "credentials": format!("cred-{name}")},
        });
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/tasks/{task_id}/pushNotificationConfigs"))
                    .header("content-type", "application/json")
                    .header("A2A-Version", "1.0")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_success(), "cfg-{name} create");
    }

    let cancel_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/tasks/{task_id}:cancel"))
                .header("A2A-Version", "1.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);

    // A POST with the wrong credentials matches no mock (404), so three
    // successful matches mean each config got exactly its own POST.
    let reqs = await_exactly_n_requests(&mock, 3, Duration::from_secs(3)).await;
    for req in &reqs {
        let posted = posted_task(req);
        assert_eq!(posted["status"]["state"], "TASK_STATE_CANCELED");
    }
    drop(mock);
}

// ---------------------------------------------------------------------------
// Inline push config (`SendMessageConfiguration.taskPushNotificationConfig`)
// delivered end to end, on blocking and streaming sends. The executor
// emits three artifact chunks before completing: artifacts do not
// trigger delivery, so exactly one POST — the terminal one — arrives,
// carrying all three artifacts.
// ---------------------------------------------------------------------------

struct ArtifactsThenCompleteExecutor;

#[async_trait]
impl AgentExecutor for ArtifactsThenCompleteExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        _msg: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        for i in 0..3 {
            let artifact = turul_a2a_types::Artifact::new(
                format!("art-{i}"),
                vec![turul_a2a_types::Part::text(format!("chunk {i}"))],
            );
            ctx.events.emit_artifact(artifact, false, true).await?;
        }
        ctx.events.complete(None).await.map(|_| ())
    }
    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        push_and_streaming_card()
    }
}

async fn inline_config_delivers_once(send_path: &str) {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/inline-hook"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer inline-cred",
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock)
        .await;

    let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
    let server = A2aServer::builder()
        .executor(ArtifactsThenCompleteExecutor)
        .storage(storage.clone())
        .push_delivery_store(storage.clone(), common::push_transport())
        .allow_insecure_push_urls(true)
        .push_max_attempts(1)
        .push_backoff_cap(Duration::from_millis(10))
        .push_claim_expiry(Duration::from_secs(5))
        .build()
        .expect("server build");
    let router = server.handler();

    let send_body = serde_json::json!({
        "message": {
            "messageId": uuid::Uuid::now_v7().to_string(),
            "role": "ROLE_USER",
            "parts": [{"text": "go"}],
        },
        "configuration": {
            "taskPushNotificationConfig": {
                "url": format!("{}/inline-hook", mock.uri()),
                "authentication": {"scheme": "Bearer", "credentials": "inline-cred"},
            },
        },
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(send_path)
                .header("content-type", "application/json")
                .header("A2A-Version", "1.0")
                .body(Body::from(send_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{send_path}");
    let _ = resp.into_body().collect(usize::MAX).await.unwrap();

    let reqs = await_exactly_n_requests(&mock, 1, Duration::from_secs(3)).await;
    let posted = posted_task(&reqs[0]);
    assert_eq!(posted["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(
        posted["artifacts"].as_array().map(Vec::len),
        Some(3),
        "the terminal snapshot carries every artifact"
    );
    drop(mock);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn inline_push_config_on_blocking_send_delivers_one_terminal_post() {
    inline_config_delivers_once("/message:send").await;
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn inline_push_config_on_streaming_send_delivers_one_terminal_post() {
    inline_config_delivers_once("/message:stream").await;
}

fn push_and_streaming_card() -> turul_a2a_proto::AgentCard {
    turul_a2a_proto::AgentCard {
        capabilities: Some(turul_a2a_proto::AgentCapabilities {
            streaming: Some(true),
            push_notifications: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Outbound URL allowlist installed on the server builder.
// ---------------------------------------------------------------------------

/// The builder's validator reaches the delivery worker: a webhook URL
/// it refuses is never POSTed and is recorded as an SSRF-blocked failed
/// delivery, while an allowed URL on the same task is delivered.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn builder_outbound_url_validator_refuses_unlisted_webhooks() {
    use turul_a2a::push::{A2aPushDeliveryStore, DeliveryErrorClass};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&mock)
        .await;

    let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
    let server = A2aServer::builder()
        .executor(PushCapableExecutor)
        .storage(storage.clone())
        .push_delivery_store(storage.clone(), common::push_transport())
        .allow_insecure_push_urls(true)
        .outbound_url_validator(Arc::new(|url: &url::Url| {
            if url.path() == "/allowed" {
                Ok(())
            } else {
                Err("not on the allowlist".into())
            }
        }))
        .cancel_handler_grace(Duration::from_millis(50))
        .cancel_handler_poll_interval(Duration::from_millis(10))
        .push_max_attempts(1)
        .push_backoff_cap(Duration::from_millis(10))
        .push_claim_expiry(Duration::from_secs(5))
        .build()
        .expect("server build");
    let router = server.handler();

    let task_id = "task-server-push-allowlist";
    seed_working_task(&storage, task_id).await;
    create_push_config(
        &router,
        task_id,
        "cfg-allowed",
        &format!("{}/allowed", mock.uri()),
    )
    .await;
    create_push_config(
        &router,
        task_id,
        "cfg-refused",
        &format!("{}/refused", mock.uri()),
    )
    .await;
    cancel_task(&router, task_id).await;

    let reqs = await_exactly_n_requests(&mock, 1, Duration::from_secs(3)).await;
    assert_eq!(reqs[0].url.path(), "/allowed");

    let failed = storage
        .list_failed_deliveries("", std::time::SystemTime::UNIX_EPOCH, 10)
        .await
        .unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].config_id, "cfg-refused");
    assert_eq!(failed[0].last_error_class, DeliveryErrorClass::SSRFBlocked);
    assert_eq!(failed[0].delivery_attempt_count, 0, "never POSTed");
}

// ---------------------------------------------------------------------------
// Push-config cache invalidation on delete through the server.
// ---------------------------------------------------------------------------

/// With a config cache TTL far longer than the test, deleting the push
/// config through the server's HTTP surface still stops an in-flight
/// delivery at its next attempt (A2A v1.0.1 §3.1.10): the delete drops
/// the cached config, so the worker re-reads and abandons.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn deleting_a_config_through_the_server_stops_a_cached_delivery() {
    use turul_a2a::push::A2aPushDeliveryStore;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&mock)
        .await;

    let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
    let server = A2aServer::builder()
        .executor(PushCapableExecutor)
        .storage(storage.clone())
        .push_delivery_store(storage.clone(), common::push_transport())
        .allow_insecure_push_urls(true)
        .cancel_handler_grace(Duration::from_millis(50))
        .cancel_handler_poll_interval(Duration::from_millis(10))
        .push_max_attempts(5)
        .push_backoff_base(Duration::from_millis(500))
        .push_backoff_cap(Duration::from_millis(500))
        .push_backoff_jitter(0.0)
        .push_claim_expiry(Duration::from_secs(30))
        .push_config_cache_ttl(Duration::from_secs(3600))
        .build()
        .expect("server build");
    let router = server.handler();

    let task_id = "task-server-push-cache";
    seed_working_task(&storage, task_id).await;
    create_push_config(
        &router,
        task_id,
        "cfg-cached",
        &format!("{}/hook", mock.uri()),
    )
    .await;
    cancel_task(&router, task_id).await;
    await_exactly_n_requests(&mock, 1, Duration::from_secs(3)).await;

    let delete = Request::builder()
        .method(Method::DELETE)
        .uri(format!(
            "/tasks/{task_id}/pushNotificationConfigs/cfg-cached"
        ))
        .header("A2A-Version", "1.0")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(delete).await.unwrap();
    assert!(resp.status().is_success(), "delete: {}", resp.status());

    // Two more backoff periods: an uninvalidated cache would POST again.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let posted = mock.received_requests().await.unwrap().len();
    assert_eq!(posted, 1, "no POST after the config was deleted");
    assert!(
        storage
            .list_failed_deliveries("", std::time::SystemTime::UNIX_EPOCH, 10)
            .await
            .unwrap()
            .is_empty(),
        "an abandoned delivery is not a failed delivery"
    );
}
