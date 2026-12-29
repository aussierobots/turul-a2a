//! Custom routes, and what a host's request context does to a request.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::Oneshot as _;
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext, ValidationContext};
use turul_a2a::server::{A2aServer, A2aServerBuilder};
use turul_a2a::storage::{A2aTaskStorage, InMemoryA2aStorage, TaskFilter};
use turul_a2a_types::{Artifact, Message, Part, Task, TaskState};
use turul_http::{Body, Handler, Request, RequestContext, RequestId, Response};
use turul_rt_core::{CancellationToken, RuntimeHandle};

/// Completes its task after `delay`, or never when there is none.
#[derive(Clone, Default)]
struct Slow {
    delay: Option<Duration>,
    ran: Arc<AtomicBool>,
}

#[async_trait]
impl AgentExecutor for Slow {
    async fn execute(
        &self,
        task: &mut Task,
        _message: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let Some(delay) = self.delay else {
            return std::future::pending().await;
        };
        tokio::time::sleep(delay).await;
        self.ran.store(true, Ordering::SeqCst);
        task.complete();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "slow".into(),
            ..Default::default()
        }
    }
}

fn builder(executor: Slow) -> A2aServerBuilder {
    A2aServer::builder().executor(executor)
}

fn says(text: &'static str) -> impl Handler {
    move |_request: Request<Body>, _cx: RequestContext| async move { Response::new(Body::from(text)) }
}

fn send() -> Request<Body> {
    Request::post("/message:send")
        .header("a2a-version", "1.0")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"message":{"messageId":"m-1","role":"ROLE_USER","parts":[{"text":"hi"}]}}"#,
        ))
        .unwrap()
}

async fn body_of(response: Response<Body>) -> String {
    let bytes = response.into_body().collect(usize::MAX).await.unwrap();
    String::from_utf8(bytes.into()).unwrap()
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_custom_route_needs_no_version_header_or_credentials() {
    let handler = builder(Slow::default())
        .route("/healthz", says("ok"))
        .middleware(Arc::new(turul_a2a_auth::ApiKeyMiddleware::new(
            Arc::new(turul_a2a_auth::StaticApiKeyLookup::new(Default::default())),
            "X-API-Key",
        )))
        .build()
        .unwrap()
        .handler();
    let request = Request::get("/healthz").body(Body::empty()).unwrap();
    let response = handler.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(body_of(response).await, "ok");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_handler_can_wrap_the_agent() {
    let agent = builder(Slow::default()).build().unwrap().handler();
    let wrapped = move |request: Request<Body>, cx: RequestContext| {
        let agent = agent.clone();
        async move {
            let mut response = agent.handle(request, cx).await;
            response
                .headers_mut()
                .insert("x-wrapped", "yes".parse().unwrap());
            response
        }
    };
    let request = Request::get("/.well-known/agent-card.json")
        .body(Body::empty())
        .unwrap();
    let response = wrapped.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["x-wrapped"], "yes");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn build_refuses_a_route_that_cannot_be_served() {
    let refused = |builder: A2aServerBuilder| builder.build().err().expect("refused").to_string();
    let twice = builder(Slow::default())
        .route("/a", says("1"))
        .route("/a", says("2"));
    assert!(refused(twice).contains("registered twice"));
    for owned in ["/message:send", "/tasks/x", "/jsonrpc", "/acme/tasks"] {
        let shadowing = builder(Slow::default()).route(owned, says("no"));
        assert!(refused(shadowing).contains("protocol"), "{owned}");
    }
    let relative = builder(Slow::default()).route("healthz", says("no"));
    assert!(refused(relative).contains("begin with"));
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn a_blocking_send_answers_before_the_hosts_deadline() {
    let handler = builder(Slow::default()).build().unwrap().handler();
    let runtime = RuntimeHandle::current();
    let scope = runtime.scope();
    let cx = RequestContext::new(
        RequestId(1),
        scope.handle(),
        CancellationToken::new(),
        Some(runtime.now() + Duration::from_secs(8)),
        None,
    );
    let started = runtime.now();
    let response = handler.handle(send(), cx).await;
    assert!(runtime.now() - started < Duration::from_secs(8));
    assert_eq!(response.status(), 200);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn a_disconnected_client_does_not_end_its_task() {
    let storage = InMemoryA2aStorage::new();
    let executor = Slow {
        delay: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let ran = executor.ran.clone();
    let handler = builder(executor)
        .storage(storage.clone())
        .build()
        .unwrap()
        .handler();

    // The host drops the handler's future when the client goes away.
    let gone = tokio::time::timeout(Duration::from_secs(1), handler.clone().oneshot(send())).await;
    assert!(gone.is_err(), "still waiting on the executor");

    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(ran.load(Ordering::SeqCst));
    let tasks = storage
        .list_tasks(TaskFilter {
            owner: Some("anonymous".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .tasks;
    assert_eq!(
        tasks[0].status().unwrap().state().unwrap(),
        TaskState::Completed
    );
}

/// Produces an artifact far larger than a socket buffer.
struct Large;

#[async_trait]
impl AgentExecutor for Large {
    async fn execute(
        &self,
        task: &mut Task,
        _message: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let part = Part::text("x".repeat(2 * 1024 * 1024));
        task.append_artifact(Artifact::new("a", vec![part]));
        task.complete();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "large".into(),
            capabilities: Some(turul_a2a_proto::AgentCapabilities {
                streaming: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_large_event_is_streamed_whole() {
    let handler = A2aServer::builder()
        .executor(Large)
        .build()
        .unwrap()
        .handler();
    let mut request = send();
    *request.uri_mut() = "/message:stream".parse().unwrap();
    let response = handler.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let body = body_of(response).await;
    assert!(body.len() > 2 * 1024 * 1024, "{}", body.len());
    assert!(body.contains("TASK_STATE_COMPLETED"));
}

/// Panics while looking at the message.
struct Panics;

#[async_trait]
impl AgentExecutor for Panics {
    async fn execute(
        &self,
        _task: &mut Task,
        _message: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        Ok(())
    }

    async fn validate_message(
        &self,
        _message: &Message,
        _ctx: &ValidationContext<'_>,
    ) -> Result<(), A2aError> {
        panic!("secret-detail")
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard::default()
    }
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_panic_during_a_send_is_not_described_to_the_client() {
    let handler = A2aServer::builder()
        .executor(Panics)
        .build()
        .unwrap()
        .handler();

    let response = handler.clone().oneshot(send()).await.unwrap();
    assert_eq!(response.status(), 500);
    let body = body_of(response).await;
    assert!(!body.contains("secret-detail"), "{body}");

    let call = Request::post("/jsonrpc")
        .header("a2a-version", "1.0")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":7,"method":"SendMessage","params":{"message":{"messageId":"m","role":"ROLE_USER","parts":[{"text":"hi"}]}}}"#,
        ))
        .unwrap();
    let response = handler.oneshot(call).await.unwrap();
    assert_eq!(response.status(), 200);
    let body = body_of(response).await;
    assert!(!body.contains("secret-detail"), "{body}");
    let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["error"]["code"], -32603);
}
