//! Work runs in the class of its kind, so that a computing executor does not stop the server
//! answering.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::server::A2aServer;
use turul_a2a::storage::{A2aAtomicStore, A2aStorageError, InMemoryA2aStorage};
use turul_a2a::streaming::StreamEvent;
use turul_a2a_client::response::SendResponse;
use turul_a2a_client::{A2aClient, MessageBuilder};
use turul_a2a_types::{Message, Task, TaskState, TaskStatus};
use turul_http::{TcpConnector, hyper::Client};
use turul_rt::net::Net;
use turul_rt_core::TaskClass;
use turul_rt_native::{Options, Runtime};

/// Computes on its thread, never awaiting, until it is cancelled.
struct Computes;

#[async_trait]
impl AgentExecutor for Computes {
    async fn execute(
        &self,
        _task: &mut Task,
        _message: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let began = Instant::now();
        while !ctx.cancellation.is_cancelled() {
            if began.elapsed() > Duration::from_secs(10) {
                ctx.events.complete(None).await?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        ctx.events.cancelled(None).await?;
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard::default()
    }
}

fn builder() -> turul_a2a::server::A2aServerBuilder {
    A2aServer::builder()
        .executor(Computes)
        .storage(InMemoryA2aStorage::new())
}

#[test]
fn a_cancel_is_answered_while_the_executors_compute() {
    // One worker serves requests: an executor that computed on it would stop the server.
    let options = Options::new().compute_workers(1).control_workers(1);
    let runtime = Runtime::multi_thread_with(options, 1).expect("runtime");
    runtime.block_on(async {
        let server = builder()
            .executor_class(TaskClass::Cpu)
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

        let request = MessageBuilder::new().text("go").return_immediately(true);
        let SendResponse::Task(task) = client.send_message(request.build()).await.expect("sent")
        else {
            panic!("a task");
        };
        let cancelled = client.cancel_task(task.id()).await.expect("answered");
        assert_eq!(
            cancelled.status().expect("status").state().expect("state"),
            TaskState::Canceled
        );
        server.shutdown().await;
    });
}

/// The thread each piece of work last ran on.
#[derive(Clone, Default)]
struct Ran {
    card: Arc<Mutex<String>>,
    cancel_commit: Arc<Mutex<String>>,
}

fn record(place: &Mutex<String>) {
    let thread = std::thread::current()
        .name()
        .unwrap_or_default()
        .to_string();
    *place.lock().expect("lock") = thread;
}

/// Never looks at its cancellation, so the cancel handler commits for it.
struct Deaf(Ran);

#[async_trait]
impl AgentExecutor for Deaf {
    async fn execute(
        &self,
        _task: &mut Task,
        _message: &Message,
        _ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        std::future::pending().await
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        record(&self.0.card);
        turul_a2a_proto::AgentCard::default()
    }
}

struct Watched {
    inner: InMemoryA2aStorage,
    ran: Ran,
}

#[async_trait]
impl A2aAtomicStore for Watched {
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
        if status.state().ok() == Some(TaskState::Canceled) {
            record(&self.ran.cancel_commit);
        }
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

#[test]
fn reads_and_the_cancel_commit_run_on_the_control_worker() {
    let options = Options::new().control_workers(1);
    let runtime = Runtime::multi_thread_with(options, 1).expect("runtime");
    runtime.block_on(async {
        let (ran, storage) = (Ran::default(), InMemoryA2aStorage::new());
        let server = A2aServer::builder()
            .executor(Deaf(ran.clone()))
            .storage(storage.clone())
            .atomic_store(Watched {
                inner: storage,
                ran: ran.clone(),
            })
            .cancel_handler_grace(Duration::from_millis(50))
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
        let url = format!("http://{}", server.local_addr());

        let client = A2aClient::discover(url, Arc::new(http))
            .await
            .expect("card");
        let card = ran.card.lock().expect("lock").clone();
        assert!(card.contains("control"), "the card was read on {card:?}");

        let request = MessageBuilder::new().text("go").return_immediately(true);
        let SendResponse::Task(task) = client.send_message(request.build()).await.expect("sent")
        else {
            panic!("a task");
        };
        client.cancel_task(task.id()).await.expect("cancelled");
        let commit = ran.cancel_commit.lock().expect("lock").clone();
        assert!(
            commit.contains("control"),
            "the cancel was committed on {commit:?}"
        );
        server.shutdown().await;
    });
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn build_refuses_control_as_an_executor_class() {
    for class in [TaskClass::Control, TaskClass::Blocking] {
        let refused = builder().executor_class(class).build();
        assert!(refused.is_err(), "{class:?}");
    }
}
