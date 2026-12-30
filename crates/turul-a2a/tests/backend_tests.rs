//! A served agent, driven by the client over real sockets, on the native and the Tokio
//! backend.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::Semaphore;
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::server::{A2aServer, RunningA2aServer};
use turul_a2a::storage::{A2aEventStore, A2aStorageError, A2aTaskStorage, InMemoryA2aStorage};
use turul_a2a::streaming::StreamEvent as StoredEvent;
use turul_a2a_client::response::SendResponse;
use turul_a2a_client::{A2aClient, MessageBuilder, StreamEvent, TypedSseStream};
use turul_a2a_types::{Artifact, Message, Part, Task, TaskState};
use turul_http::{TcpConnector, hyper::Client};
use turul_rt::net::Net;
use turul_rt_core::RuntimeHandle;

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

on_both_backends!(
    a_send_and_a_stream_are_served,
    concurrent_subscribers_get_the_same_events_in_order,
    a_subscriber_that_leaves_stops_being_polled_for,
    a_task_is_cancelled,
    an_interrupted_task_is_resumed,
    an_authorisation_pause_keeps_the_stream_open,
    shutdown_ends_streams_and_closes_the_listener,
);

/// Does what the message's text says. `held` waits for a permit, then emits two artifacts;
/// `auth` asks for authorisation and goes on once it has a permit.
struct Agent {
    gate: Arc<Semaphore>,
}

#[async_trait]
impl AgentExecutor for Agent {
    async fn execute(
        &self,
        _task: &mut Task,
        message: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        match message.joined_text().as_str() {
            "ask" => {
                ctx.events.require_input(None).await?;
                return Ok(());
            }
            "auth" => {
                ctx.events.require_auth(None).await?;
                let _permit = self.gate.acquire().await.expect("gate");
                ctx.events.set_status(TaskState::Working, None).await?;
            }
            "wait" => {
                ctx.cancellation.cancelled().await;
                ctx.events.cancelled(None).await?;
                return Ok(());
            }
            "held" => {
                let _permit = self.gate.acquire().await.expect("gate");
                for id in ["a-1", "a-2"] {
                    let artifact = Artifact::new(id, vec![Part::text(id)]);
                    ctx.events.emit_artifact(artifact, false, true).await?;
                }
            }
            _ => {}
        }
        ctx.events.complete(None).await?;
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "backends".into(),
            capabilities: Some(turul_a2a_proto::AgentCapabilities {
                streaming: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

/// Counts how often streams read the event store.
struct CountingStore {
    inner: InMemoryA2aStorage,
    reads: Arc<AtomicUsize>,
}

#[async_trait]
impl A2aEventStore for CountingStore {
    fn backend_name(&self) -> &'static str {
        A2aEventStore::backend_name(&self.inner)
    }

    async fn append_event(
        &self,
        tenant: &str,
        task_id: &str,
        event: StoredEvent,
    ) -> Result<u64, A2aStorageError> {
        self.inner.append_event(tenant, task_id, event).await
    }

    async fn get_events_after(
        &self,
        tenant: &str,
        task_id: &str,
        after: u64,
    ) -> Result<Vec<(u64, StoredEvent)>, A2aStorageError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_events_after(tenant, task_id, after).await
    }

    async fn latest_sequence(&self, tenant: &str, task_id: &str) -> Result<u64, A2aStorageError> {
        self.inner.latest_sequence(tenant, task_id).await
    }

    async fn cleanup_expired(&self) -> Result<u64, A2aStorageError> {
        self.inner.cleanup_expired().await
    }
}

struct Served {
    server: RunningA2aServer,
    client: A2aClient,
    gate: Arc<Semaphore>,
    reads: Arc<AtomicUsize>,
    storage: InMemoryA2aStorage,
}

async fn serve() -> Served {
    let storage = InMemoryA2aStorage::new();
    let gate = Arc::new(Semaphore::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let server = A2aServer::builder()
        .executor(Agent { gate: gate.clone() })
        .storage(storage.clone())
        .event_store(CountingStore {
            inner: storage.clone(),
            reads: reads.clone(),
        })
        .shutdown_grace(Duration::from_millis(100))
        .build()
        .expect("build");
    let net = Net::current().expect("a runtime");
    let listener = net.bind(([127, 0, 0, 1], 0).into()).await.expect("bind");
    let server = server.serve(listener).expect("serve");
    let http = Client::builder()
        .connector(TcpConnector::new(net))
        .build()
        .expect("client");
    let client = A2aClient::new(format!("http://{}", server.local_addr()), Arc::new(http));
    Served {
        server,
        client,
        gate,
        reads,
        storage,
    }
}

async fn pause(duration: Duration) {
    let runtime = RuntimeHandle::current();
    runtime.sleep_until(runtime.now() + duration).await;
}

fn message(text: &str) -> MessageBuilder {
    MessageBuilder::new().text(text)
}

async fn task_of(client: &A2aClient, request: MessageBuilder) -> Task {
    match client.send_message(request.build()).await.expect("sent") {
        SendResponse::Task(task) => task,
        other => panic!("a task: {other:?}"),
    }
}

/// The id of a task that is still running.
async fn started(client: &A2aClient, text: &str) -> String {
    let task = task_of(client, message(text).return_immediately(true)).await;
    task.id().to_string()
}

fn state_of(task: &Task) -> TaskState {
    task.status().expect("status").state().expect("state")
}

async fn next(stream: &mut TypedSseStream) -> Option<StreamEvent> {
    stream.next().await.map(|item| item.expect("event").event)
}

/// What each remaining event says, in order.
async fn rest(mut stream: TypedSseStream) -> Vec<String> {
    let mut seen = Vec::new();
    while let Some(event) = next(&mut stream).await {
        seen.push(match event {
            StreamEvent::ArtifactUpdate { artifact, .. } => {
                artifact["artifactId"].as_str().unwrap_or("?").to_string()
            }
            StreamEvent::StatusUpdate { status, .. } => {
                status["state"].as_str().unwrap_or("?").to_string()
            }
            other => panic!("unexpected {other:?}"),
        });
    }
    seen
}

async fn a_send_and_a_stream_are_served() {
    let served = serve().await;
    let task = task_of(&served.client, message("echo")).await;
    assert_eq!(state_of(&task), TaskState::Completed);

    let mut stream = served
        .client
        .send_streaming_message(message("echo").build())
        .await
        .expect("stream");
    assert!(matches!(
        next(&mut stream).await,
        Some(StreamEvent::Task(_))
    ));
    let seen = rest(stream).await;
    assert_eq!(
        seen.last().map(String::as_str),
        Some("TASK_STATE_COMPLETED")
    );
    served.server.shutdown().await;
}

async fn concurrent_subscribers_get_the_same_events_in_order() {
    let served = serve().await;
    let id = started(&served.client, "held").await;
    let mut streams = Vec::new();
    for _ in 0..2 {
        let mut stream = served.client.subscribe_to_task(&id).await.expect("stream");
        assert!(matches!(
            next(&mut stream).await,
            Some(StreamEvent::Task(_))
        ));
        streams.push(stream);
    }
    served.gate.add_permits(1);
    let mut all = Vec::new();
    for stream in streams {
        all.push(rest(stream).await);
    }
    assert_eq!(all[0], all[1]);
    assert_eq!(all[0], ["a-1", "a-2", "TASK_STATE_COMPLETED"]);
    served.server.shutdown().await;
}

async fn a_subscriber_that_leaves_stops_being_polled_for() {
    let served = serve().await;
    let id = started(&served.client, "held").await;
    let mut leaving = served.client.subscribe_to_task(&id).await.expect("stream");
    assert!(matches!(
        next(&mut leaving).await,
        Some(StreamEvent::Task(_))
    ));

    drop(leaving);
    pause(Duration::from_secs(1)).await;
    let reads = served.reads.load(Ordering::SeqCst);
    pause(Duration::from_secs(5)).await;
    assert_eq!(served.reads.load(Ordering::SeqCst), reads);

    // The task went on without it, and a new subscriber sees it end.
    let mut stream = served.client.subscribe_to_task(&id).await.expect("stream");
    assert!(matches!(
        next(&mut stream).await,
        Some(StreamEvent::Task(_))
    ));
    served.gate.add_permits(1);
    assert_eq!(rest(stream).await.len(), 3);
    served.server.shutdown().await;
}

async fn a_task_is_cancelled() {
    let served = serve().await;
    let id = started(&served.client, "wait").await;
    let task = served.client.cancel_task(&id).await.expect("cancelled");
    assert_eq!(state_of(&task), TaskState::Canceled);
    served.server.shutdown().await;
}

async fn an_interrupted_task_is_resumed() {
    let served = serve().await;
    let asked = task_of(&served.client, message("ask")).await;
    assert_eq!(state_of(&asked), TaskState::InputRequired);
    let resumed = task_of(&served.client, message("echo").task_id(asked.id())).await;
    assert_eq!(resumed.id(), asked.id());
    assert_eq!(state_of(&resumed), TaskState::Completed);
    served.server.shutdown().await;
}

/// The credential arrives out of band, so the same stream carries the task on to its end.
async fn an_authorisation_pause_keeps_the_stream_open() {
    let served = serve().await;
    let mut stream = served
        .client
        .send_streaming_message(message("auth").build())
        .await
        .expect("stream");
    assert!(matches!(
        next(&mut stream).await,
        Some(StreamEvent::Task(_))
    ));
    loop {
        match next(&mut stream).await {
            Some(StreamEvent::StatusUpdate { status, .. })
                if status["state"] == "TASK_STATE_AUTH_REQUIRED" =>
            {
                break;
            }
            Some(_) => {}
            None => panic!("the stream closed on the authorisation pause"),
        }
    }
    served.gate.add_permits(1);
    let seen = rest(stream).await;
    assert_eq!(
        seen.last().map(String::as_str),
        Some("TASK_STATE_COMPLETED")
    );
    served.server.shutdown().await;
}

async fn shutdown_ends_streams_and_closes_the_listener() {
    let served = serve().await;
    let id = started(&served.client, "wait").await;
    let mut stream = served.client.subscribe_to_task(&id).await.expect("stream");
    assert!(matches!(
        next(&mut stream).await,
        Some(StreamEvent::Task(_))
    ));

    let address = served.server.local_addr();
    served.server.shutdown().await;
    assert!(rest(stream).await.is_empty(), "the stream just ends");
    assert!(std::net::TcpStream::connect(address).is_err());
    // The executor was cancelled after the grace and ended its own task.
    let task = served
        .storage
        .get_task("", &id, "anonymous", None)
        .await
        .expect("read")
        .expect("kept");
    assert_eq!(state_of(&task), TaskState::Canceled);
}
