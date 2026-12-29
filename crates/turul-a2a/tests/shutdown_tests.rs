//! What graceful shutdown does with sends, executors and streams.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::Oneshot as _;
use turul_a2a::A2aHandler;
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::server::{A2aServer, A2aServerBuilder};
use turul_a2a::storage::{
    A2aAtomicStore, A2aStorageError, A2aTaskStorage, InMemoryA2aStorage, TaskFilter,
};
use turul_a2a::streaming::StreamEvent;
use turul_a2a_types::{Message, Task, TaskState, TaskStatus};
use turul_http::{Body, Request, Response};

#[derive(Clone, Copy)]
enum Behaviour {
    /// Completes after five seconds.
    Finishes,
    /// Never looks at its cancellation token.
    Overruns,
    /// Ends CANCELED as soon as its token is tripped.
    Honours,
    /// Asks its client for more and returns.
    Asks,
    /// Holds its thread for three seconds, then tries to complete.
    Blocks,
}

#[derive(Clone)]
struct Agent {
    behaviour: Behaviour,
    stopped: Arc<AtomicBool>,
}

struct OnDrop(Arc<AtomicBool>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl AgentExecutor for Agent {
    async fn execute(
        &self,
        task: &mut Task,
        _message: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let _stopped = OnDrop(self.stopped.clone());
        match self.behaviour {
            Behaviour::Finishes => {
                tokio::time::sleep(Duration::from_secs(5)).await;
                task.complete();
            }
            Behaviour::Overruns => std::future::pending().await,
            Behaviour::Honours => {
                ctx.cancellation.cancelled().await;
                ctx.events.cancelled(None).await?;
            }
            Behaviour::Blocks => {
                std::thread::sleep(Duration::from_secs(3));
                task.complete();
            }
            Behaviour::Asks => {
                ctx.events.require_input(None).await?;
            }
        }
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "shutdown".into(),
            capabilities: Some(turul_a2a_proto::AgentCapabilities {
                streaming: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

struct Fixture {
    server: A2aServer,
    handler: A2aHandler,
    storage: InMemoryA2aStorage,
    stopped: Arc<AtomicBool>,
}

fn builder(behaviour: Behaviour, storage: &InMemoryA2aStorage) -> A2aServerBuilder {
    A2aServer::builder()
        .executor(Agent {
            behaviour,
            stopped: Arc::default(),
        })
        .storage(storage.clone())
}

fn fixture(behaviour: Behaviour) -> Fixture {
    let storage = InMemoryA2aStorage::new();
    let stopped = Arc::new(AtomicBool::new(false));
    let server = A2aServer::builder()
        .executor(Agent {
            behaviour,
            stopped: stopped.clone(),
        })
        .storage(storage.clone())
        .timeout_abort_grace(Duration::from_millis(500))
        .build()
        .expect("build");
    let handler = server.handler();
    Fixture {
        server,
        handler,
        storage,
        stopped,
    }
}

fn send(path: &str, return_immediately: bool) -> Request<Body> {
    let body = format!(
        r#"{{"message":{{"messageId":"m-1","role":"ROLE_USER","parts":[{{"text":"hi"}}]}},"configuration":{{"returnImmediately":{return_immediately}}}}}"#
    );
    Request::post(path)
        .header("a2a-version", "1.0")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

async fn text_of(response: Response<Body>) -> String {
    let bytes = response.into_body().collect(usize::MAX).await.unwrap();
    String::from_utf8(bytes.into()).unwrap()
}

/// The state and status text of the only task, if there is one.
async fn only_task(storage: &InMemoryA2aStorage) -> Option<(TaskState, String)> {
    let page = storage
        .list_tasks(TaskFilter {
            owner: Some("anonymous".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let status = page.tasks.first()?.status()?;
    let text = serde_json::to_string(&page.tasks[0]).unwrap();
    Some((status.state().unwrap(), text))
}

async fn accepted(f: &Fixture) {
    let response = f
        .handler
        .clone()
        .oneshot(send("/message:send", true))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // Let the executor start.
    tokio::time::sleep(Duration::from_millis(10)).await;
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn an_executor_that_finishes_in_the_grace_keeps_its_result() {
    let f = fixture(Behaviour::Finishes);
    accepted(&f).await;
    f.server.shutdown(Duration::from_secs(30)).await;
    assert_eq!(only_task(&f.storage).await.unwrap().0, TaskState::Completed);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn an_executor_that_overruns_the_grace_is_stopped_and_its_task_failed() {
    let f = fixture(Behaviour::Overruns);
    accepted(&f).await;
    f.server.shutdown(Duration::from_secs(3)).await;
    assert!(f.stopped.load(Ordering::SeqCst));
    let (state, task) = only_task(&f.storage).await.unwrap();
    assert_eq!(state, TaskState::Failed);
    assert!(task.contains("server shut down"), "{task}");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn an_executor_that_honours_its_token_ends_canceled() {
    let f = fixture(Behaviour::Honours);
    accepted(&f).await;
    f.server.shutdown(Duration::from_secs(3)).await;
    assert_eq!(only_task(&f.storage).await.unwrap().0, TaskState::Canceled);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn a_task_waiting_on_the_client_is_left_alone() {
    let f = fixture(Behaviour::Asks);
    accepted(&f).await;
    f.server.shutdown(Duration::from_secs(3)).await;
    assert_eq!(
        only_task(&f.storage).await.unwrap().0,
        TaskState::InputRequired
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn a_blocking_send_whose_executor_is_stopped_gets_the_failed_task() {
    let f = fixture(Behaviour::Overruns);
    let handler = f.handler.clone();
    let waiting = tokio::spawn(handler.oneshot(send("/message:send", false)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    f.server.shutdown(Duration::from_secs(3)).await;
    let response = waiting.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    let body = text_of(response).await;
    assert!(body.contains("TASK_STATE_FAILED"), "{body}");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn an_open_stream_ends_when_shutdown_begins() {
    let f = fixture(Behaviour::Overruns);
    let response = f
        .handler
        .clone()
        .oneshot(send("/message:stream", false))
        .await
        .unwrap();
    let reading = tokio::spawn(text_of(response));
    tokio::time::sleep(Duration::from_millis(10)).await;
    f.server.shutdown(Duration::from_secs(3)).await;
    let body = reading.await.unwrap();
    assert!(!body.contains("TASK_STATE_FAILED"), "{body}");
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_handler_refuses_sends_after_shutdown_and_writes_nothing() {
    let f = fixture(Behaviour::Finishes);
    f.server.shutdown(Duration::from_secs(3)).await;
    for path in ["/message:send", "/message:stream"] {
        let response = f.handler.clone().oneshot(send(path, false)).await.unwrap();
        assert_eq!(response.status(), 503, "{path}");
    }
    assert!(only_task(&f.storage).await.is_none());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn shutdown_with_nothing_running_returns_at_once() {
    let f = fixture(Behaviour::Finishes);
    let started = tokio::time::Instant::now();
    f.server.shutdown(Duration::from_secs(30)).await;
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn dropping_the_server_commits_nothing() {
    let f = fixture(Behaviour::Overruns);
    accepted(&f).await;
    drop((f.server, f.handler));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(f.stopped.load(Ordering::SeqCst));
    assert_eq!(only_task(&f.storage).await.unwrap().0, TaskState::Working);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn a_served_server_answers_its_blocking_send_and_then_stops_listening() {
    let storage = InMemoryA2aStorage::new();
    let server = builder(Behaviour::Honours, &storage)
        .shutdown_grace(Duration::from_millis(100))
        .bind(([127, 0, 0, 1], 0))
        .build()
        .expect("build");
    let listener = turul_rt::net::Net::current()
        .unwrap()
        .bind(([127, 0, 0, 1], 0).into())
        .await
        .unwrap();
    let running = server.serve(listener).expect("serve");
    let address = running.local_addr();

    let url = format!("http://{address}/message:send");
    let waiting = tokio::spawn(async move {
        reqwest::Client::new()
            .post(url)
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(r#"{"message":{"messageId":"m-1","role":"ROLE_USER","parts":[{"text":"hi"}]}}"#)
            .send()
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    running.shutdown().await;

    let response = waiting.await.unwrap().expect("answered");
    assert_eq!(response.status(), 200);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("TASK_STATE_CANCELED")
    );
    assert!(std::net::TcpStream::connect(address).is_err());
}

#[test]
fn an_executor_that_never_yields_does_not_block_shutdown() {
    turul_rt_tokio::Runtime::multi_thread(2)
        .unwrap()
        .block_on(never_yields());
}

async fn never_yields() {
    let f = fixture(Behaviour::Blocks);
    accepted(&f).await;
    let started = std::time::Instant::now();
    f.server.shutdown(Duration::from_millis(50)).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(only_task(&f.storage).await.unwrap().0, TaskState::Failed);
    // Its late write is refused.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(only_task(&f.storage).await.unwrap().0, TaskState::Failed);
}

/// Task creation takes `delay`; every write then goes to the wrapped store.
struct SlowCreate {
    inner: InMemoryA2aStorage,
    delay: Duration,
}

#[async_trait]
impl A2aAtomicStore for SlowCreate {
    fn backend_name(&self) -> &'static str {
        A2aAtomicStore::backend_name(&self.inner)
    }

    fn push_dispatch_enabled(&self) -> bool {
        A2aAtomicStore::push_dispatch_enabled(&self.inner)
    }

    async fn create_task_with_events(
        &self,
        tenant: &str,
        owner: &str,
        task: Task,
        events: Vec<StreamEvent>,
    ) -> Result<(Task, Vec<u64>), A2aStorageError> {
        tokio::time::sleep(self.delay).await;
        self.inner
            .create_task_with_events(tenant, owner, task, events)
            .await
    }

    async fn update_task_status_with_events(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        status: TaskStatus,
        events: Vec<StreamEvent>,
    ) -> Result<(Task, Vec<u64>), A2aStorageError> {
        self.inner
            .update_task_status_with_events(tenant, task_id, owner, status, events)
            .await
    }

    async fn update_task_with_events(
        &self,
        tenant: &str,
        owner: &str,
        task: Task,
        events: Vec<StreamEvent>,
    ) -> Result<Vec<u64>, A2aStorageError> {
        self.inner
            .update_task_with_events(tenant, owner, task, events)
            .await
    }
}

/// A server whose send is half way through its first write when shutdown begins.
async fn shut_down_during_a_write(delay: Duration) -> InMemoryA2aStorage {
    let storage = InMemoryA2aStorage::new();
    let server = builder(Behaviour::Overruns, &storage)
        .atomic_store(SlowCreate {
            inner: storage.clone(),
            delay,
        })
        .build()
        .expect("build");
    let sending = tokio::spawn(server.handler().oneshot(send("/message:send", true)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    let started = tokio::time::Instant::now();
    server.shutdown(Duration::ZERO).await;
    assert!(started.elapsed() < Duration::from_secs(20));
    sending.abort();
    storage
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn a_send_that_registers_after_the_grace_does_not_stay_working() {
    let storage = shut_down_during_a_write(Duration::from_secs(2)).await;
    assert_eq!(only_task(&storage).await.unwrap().0, TaskState::Failed);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime, start_paused)]
async fn shutdown_returns_though_a_send_never_finishes_writing() {
    let storage = shut_down_during_a_write(Duration::from_secs(3600)).await;
    assert!(only_task(&storage).await.is_none());
}
