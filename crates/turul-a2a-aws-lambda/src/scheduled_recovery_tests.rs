//! Tests for [`LambdaScheduledRecoveryHandler`].
//!
//! The scheduled handler is the mandatory backstop: when DynamoDB
//! Streams are unavailable (non-DDB backends, stream stalled, poison
//! record) it is the ONLY path from a durable marker to a webhook
//! POST. These tests pin that invariant — a single `run_sweep()`
//! call must recover stale markers and redispatch stuck claims
//! without relying on any post-return background task.

use std::sync::Arc;

use async_trait::async_trait;
use turul_a2a::push::delivery::{PushDeliveryConfig, PushDeliveryWorker};
use turul_a2a::push::{A2aPushDeliveryStore, PendingDispatch, PushDispatcher, ReclaimableClaim};
use turul_a2a::storage::{
    A2aAtomicStore, A2aPushNotificationStorage, A2aStorageError, A2aTaskStorage, InMemoryA2aStorage,
};
use turul_a2a::streaming::{StatusUpdatePayload, StreamEvent};
use turul_a2a_types::{Message, Task, TaskState, TaskStatus};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::scheduled_recovery::{LambdaScheduledRecoveryConfig, LambdaScheduledRecoveryHandler};

async fn build_stack() -> (
    Arc<InMemoryA2aStorage>,
    Arc<PushDispatcher>,
    Arc<dyn A2aPushDeliveryStore>,
) {
    let storage = Arc::new(InMemoryA2aStorage::new().with_push_dispatch_enabled(true));
    let delivery: Arc<dyn A2aPushDeliveryStore> = storage.clone();
    let push_storage: Arc<dyn A2aPushNotificationStorage> = storage.clone();
    let task_storage: Arc<dyn A2aTaskStorage> = storage.clone();
    let mut cfg = PushDeliveryConfig::default();
    cfg.max_attempts = 1;
    cfg.backoff_base = std::time::Duration::from_millis(1);
    cfg.backoff_cap = std::time::Duration::from_millis(1);
    cfg.backoff_jitter = 0.0;
    cfg.request_timeout = std::time::Duration::from_secs(1);
    cfg.connect_timeout = std::time::Duration::from_millis(500);
    cfg.read_timeout = std::time::Duration::from_secs(1);
    cfg.claim_expiry = std::time::Duration::from_millis(50);
    cfg.max_payload_bytes = 64 * 1024;
    cfg.allow_insecure_urls = true;
    let worker = Arc::new(PushDeliveryWorker::new(
        delivery.clone(),
        cfg,
        None,
        "scheduled-recovery-test".into(),
        push_transport(),
    ));
    let dispatcher = Arc::new(PushDispatcher::new(
        worker,
        push_storage,
        task_storage,
        crate::test_service(),
    ));
    (storage, dispatcher, delivery)
}

async fn seed_task_with_marker(
    storage: &Arc<InMemoryA2aStorage>,
    webhook_url: &str,
    task_id: &str,
) -> (String, String, String, u64) {
    let tenant = "t-sched";
    let owner = "owner-1";
    let ctx = "ctx-sched";
    let working = Task::new(task_id, TaskStatus::new(TaskState::Working)).with_context_id(ctx);
    A2aTaskStorage::create_task(storage.as_ref(), tenant, owner, working)
        .await
        .expect("seed task");
    A2aPushNotificationStorage::create_config(
        storage.as_ref(),
        tenant,
        turul_a2a_proto::TaskPushNotificationConfig {
            tenant: tenant.into(),
            id: format!("{task_id}-cfg"),
            task_id: task_id.into(),
            url: webhook_url.to_string(),
            token: String::new(),
            authentication: None,
        },
    )
    .await
    .expect("seed config");
    let completed = TaskStatus::new(TaskState::Completed);
    let evt = StreamEvent::StatusUpdate {
        status_update: StatusUpdatePayload {
            task_id: task_id.into(),
            context_id: ctx.into(),
            status: serde_json::to_value(&completed).unwrap(),
        },
    };
    let (_t, seqs) = storage
        .update_task_status_with_events(tenant, task_id, owner, completed, vec![evt])
        .await
        .expect("terminal commit");
    (tenant.into(), task_id.into(), owner.into(), seqs[0])
}

// ---------- Release-gate tests ----------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scheduled_sweep_recovers_stale_marker_and_fires_post() {
    // A marker committed before this tick's cutoff is picked up by
    // list_stale_pending_dispatches and redispatched → exactly one
    // POST lands; the marker is gone.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock)
        .await;

    let (storage, dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, _owner, seq) =
        seed_task_with_marker(&storage, &format!("{}/webhook", mock.uri()), "t-stale").await;

    // Configure a zero-length stale cutoff so the just-written marker
    // qualifies immediately. The stale cutoff is operator-tuned, not
    // hard-coded; tests set it to the shortest value that admits the
    // seeded marker.
    let handler = LambdaScheduledRecoveryHandler::new(dispatcher, delivery.clone()).with_config(
        LambdaScheduledRecoveryConfig {
            stale_cutoff: std::time::Duration::ZERO,
            stale_markers_limit: 16,
            reclaimable_claims_limit: 16,
        },
    );
    let response = handler.run_sweep().await;

    assert_eq!(response.stale_markers_found, 1);
    assert_eq!(response.stale_markers_recovered, 1);
    assert_eq!(response.stale_markers_transient_errors, 0);
    assert!(
        response.errors.is_empty(),
        "no errors expected: {:?}",
        response.errors
    );

    // Marker must have been deleted by the redispatch path.
    let remaining = delivery
        .list_stale_pending_dispatches(
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            16,
        )
        .await
        .expect("list");
    assert!(
        remaining
            .iter()
            .all(|p| !(p.tenant == tenant && p.task_id == task_id && p.event_sequence == seq)),
        "marker must be deleted after successful sweep; remaining: {remaining:?}"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scheduled_sweep_counts_transient_error_and_retains_marker() {
    // a marker that hits a transient error on
    // try_redispatch_pending is counted in
    // stale_markers_transient_errors and the marker is retained for
    // the next tick.
    //
    // We inject the transient failure by wrapping task_storage in a
    // one-shot-fail adapter so get_task returns Err exactly once.
    struct FlakyTaskStorage {
        inner: Arc<InMemoryA2aStorage>,
        fail_once: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl A2aTaskStorage for FlakyTaskStorage {
        fn backend_name(&self) -> &'static str {
            "in-memory"
        }
        async fn get_task(
            &self,
            t: &str,
            id: &str,
            o: &str,
            h: Option<i32>,
        ) -> Result<Option<Task>, A2aStorageError> {
            use std::sync::atomic::Ordering;
            if self.fail_once.swap(false, Ordering::SeqCst) {
                return Err(A2aStorageError::DatabaseError("simulated transient".into()));
            }
            self.inner.get_task(t, id, o, h).await
        }
        async fn create_task(&self, t: &str, o: &str, task: Task) -> Result<Task, A2aStorageError> {
            self.inner.create_task(t, o, task).await
        }
        async fn update_task(&self, t: &str, o: &str, task: Task) -> Result<(), A2aStorageError> {
            self.inner.update_task(t, o, task).await
        }
        async fn delete_task(&self, t: &str, id: &str, o: &str) -> Result<bool, A2aStorageError> {
            self.inner.delete_task(t, id, o).await
        }
        async fn list_tasks(
            &self,
            f: turul_a2a::storage::TaskFilter,
        ) -> Result<turul_a2a::storage::TaskListPage, A2aStorageError> {
            self.inner.list_tasks(f).await
        }
        async fn update_task_status(
            &self,
            t: &str,
            id: &str,
            o: &str,
            s: TaskStatus,
        ) -> Result<Task, A2aStorageError> {
            self.inner.update_task_status(t, id, o, s).await
        }
        async fn append_message(
            &self,
            t: &str,
            id: &str,
            o: &str,
            m: Message,
        ) -> Result<(), A2aStorageError> {
            self.inner.append_message(t, id, o, m).await
        }
        async fn append_artifact(
            &self,
            t: &str,
            id: &str,
            o: &str,
            a: turul_a2a_types::Artifact,
            append: bool,
            last: bool,
        ) -> Result<(), A2aStorageError> {
            self.inner.append_artifact(t, id, o, a, append, last).await
        }
        async fn task_count(&self) -> Result<usize, A2aStorageError> {
            self.inner.task_count().await
        }
        async fn maintenance(&self) -> Result<(), A2aStorageError> {
            self.inner.maintenance().await
        }
        async fn set_cancel_requested(
            &self,
            t: &str,
            id: &str,
            o: &str,
        ) -> Result<(), A2aStorageError> {
            self.inner.set_cancel_requested(t, id, o).await
        }
    }

    let (storage, _dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, _owner, seq) =
        seed_task_with_marker(&storage, "http://unused.invalid/webhook", "t-flaky").await;

    let flaky = Arc::new(FlakyTaskStorage {
        inner: storage.clone(),
        fail_once: std::sync::atomic::AtomicBool::new(true),
    });
    let mut cfg = PushDeliveryConfig::default();
    cfg.max_attempts = 1;
    cfg.backoff_base = std::time::Duration::from_millis(1);
    cfg.backoff_cap = std::time::Duration::from_millis(1);
    cfg.backoff_jitter = 0.0;
    cfg.request_timeout = std::time::Duration::from_secs(1);
    cfg.connect_timeout = std::time::Duration::from_millis(500);
    cfg.read_timeout = std::time::Duration::from_secs(1);
    cfg.claim_expiry = std::time::Duration::from_secs(30);
    cfg.max_payload_bytes = 64 * 1024;
    cfg.allow_insecure_urls = true;
    let worker = Arc::new(PushDeliveryWorker::new(
        delivery.clone(),
        cfg,
        None,
        "flaky-sched-test".into(),
        push_transport(),
    ));
    let push_storage: Arc<dyn A2aPushNotificationStorage> = storage.clone();
    let dispatcher = Arc::new(PushDispatcher::new(
        worker,
        push_storage,
        flaky,
        crate::test_service(),
    ));

    let handler = LambdaScheduledRecoveryHandler::new(dispatcher, delivery.clone()).with_config(
        LambdaScheduledRecoveryConfig {
            stale_cutoff: std::time::Duration::ZERO,
            stale_markers_limit: 16,
            reclaimable_claims_limit: 16,
        },
    );
    let response = handler.run_sweep().await;

    assert_eq!(response.stale_markers_found, 1);
    assert_eq!(response.stale_markers_recovered, 0);
    assert_eq!(response.stale_markers_transient_errors, 1);
    assert!(
        !response.errors.is_empty(),
        "transient error must be sampled into response.errors"
    );
    assert!(
        response.errors[0].contains("simulated transient"),
        "sampled error must include the transient reason: {:?}",
        response.errors
    );

    // Marker must still be present for the next tick.
    let remaining = delivery
        .list_stale_pending_dispatches(
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            16,
        )
        .await
        .expect("list");
    assert!(
        remaining
            .iter()
            .any(|p| p.tenant == tenant && p.task_id == task_id && p.event_sequence == seq),
        "transient-error marker must be retained; remaining: {remaining:?}"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scheduled_sweep_processes_reclaimable_claims() {
    // Reclaimable claim rows are enumerated and redispatched. Here
    // we seed an expired non-terminal claim row directly, then run a
    // sweep and verify reclaimable_claims_processed reflects the row.
    let (storage, dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, _owner, seq) =
        seed_task_with_marker(&storage, "http://unused.invalid/webhook", "t-reclaim").await;

    // Create a claim with a very short expiry so it is immediately
    // reclaimable. `delivery.claim_delivery` is the public path.
    let claim = delivery
        .claim_delivery(
            &tenant,
            &task_id,
            seq,
            &format!("{task_id}-cfg"),
            "instance-A",
            "owner-1",
            std::time::Duration::from_millis(1),
        )
        .await
        .expect("claim");
    let _ = claim; // we don't need the returned claim, only its row

    // Wait out the tiny expiry.
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    let handler = LambdaScheduledRecoveryHandler::new(dispatcher, delivery.clone()).with_config(
        LambdaScheduledRecoveryConfig {
            stale_cutoff: std::time::Duration::from_secs(60 * 60),
            stale_markers_limit: 16,
            reclaimable_claims_limit: 16,
        },
    );
    let response = handler.run_sweep().await;

    assert_eq!(
        response.reclaimable_claims_found, 1,
        "expired non-terminal claim must be found"
    );
    assert_eq!(
        response.reclaimable_claims_processed, 1,
        "the row must be driven through redispatch_one"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scheduled_sweep_no_work_returns_zero_counts() {
    // Fresh stack, nothing seeded. Sweep should be a clean no-op.
    let (_storage, dispatcher, delivery) = build_stack().await;
    let handler = LambdaScheduledRecoveryHandler::new(dispatcher, delivery);
    let response = handler.run_sweep().await;

    assert_eq!(response.stale_markers_found, 0);
    assert_eq!(response.stale_markers_recovered, 0);
    assert_eq!(response.stale_markers_transient_errors, 0);
    assert_eq!(response.reclaimable_claims_found, 0);
    assert_eq!(response.reclaimable_claims_processed, 0);
    assert!(response.errors.is_empty());
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scheduled_sweep_respects_stale_markers_limit() {
    // The batch limit caps the markers processed per tick, so a
    // scheduler outage doesn't produce unbounded work when it
    // recovers; markers beyond the limit survive to the next tick.
    let (storage, dispatcher, delivery) = build_stack().await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(3)
        .mount(&mock)
        .await;
    let url = format!("{}/webhook", mock.uri());
    for i in 0..3 {
        let _ = seed_task_with_marker(&storage, &url, &format!("task-{i}")).await;
    }

    let handler = LambdaScheduledRecoveryHandler::new(dispatcher, delivery.clone()).with_config(
        LambdaScheduledRecoveryConfig {
            stale_cutoff: std::time::Duration::ZERO,
            stale_markers_limit: 2, // cap
            reclaimable_claims_limit: 16,
        },
    );
    let remaining = || async {
        delivery
            .list_stale_pending_dispatches(
                std::time::SystemTime::now() + std::time::Duration::from_secs(60),
                16,
            )
            .await
            .expect("list")
            .len()
    };

    let first = handler.run_sweep().await;
    assert_eq!(
        first.stale_markers_found, 2,
        "stale_markers_limit=2 must cap the first-tick batch: {first:?}"
    );
    assert_eq!(first.stale_markers_recovered, 2);
    assert_eq!(mock.received_requests().await.unwrap().len(), 2);
    assert_eq!(
        remaining().await,
        1,
        "the third marker waits for the next tick"
    );

    let second = handler.run_sweep().await;
    assert_eq!(second.stale_markers_found, 1, "{second:?}");
    assert_eq!(second.stale_markers_recovered, 1);
    assert_eq!(mock.received_requests().await.unwrap().len(), 3);
    assert_eq!(remaining().await, 0);

    let third = handler.run_sweep().await;
    assert_eq!(third.stale_markers_found, 0, "{third:?}");
    drop(mock);
}

#[test]
fn readme_states_the_lambda_push_recovery_requirements() {
    let readme = include_str!("../README.md");
    for required in [
        "EventBridge Scheduler",
        "Mandatory backstop for all backends",
        "DynamoDB Stream",
        "with_push_dispatch_enabled(true)",
    ] {
        assert!(
            readme.contains(required),
            "crate README must state: {required}"
        );
    }
}

// Tiny lints referenced so the `ReclaimableClaim`/`PendingDispatch` imports
// don't get flagged as unused on a build where the transient test is
// excluded. Accessing types is enough.
fn _assert_reexports(_p: PendingDispatch, _c: ReclaimableClaim) {}

// --------------------------------------------------------------------------
// Idle-task sweep stage
// --------------------------------------------------------------------------

struct IdleExecutor;

#[async_trait]
impl turul_a2a::executor::AgentExecutor for IdleExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        _msg: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), turul_a2a::error::A2aError> {
        Ok(())
    }
    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a::card_builder::AgentCardBuilder::new("Idle", "1.0.0")
            .url("http://localhost", "JSONRPC", "1.0")
            .build()
            .unwrap()
    }
}

async fn seed_input_required(storage: &InMemoryA2aStorage, id: &str) {
    let task =
        Task::new(id, TaskStatus::new(TaskState::Submitted)).with_context_id(format!("ctx-{id}"));
    storage.create_task("", "anonymous", task).await.unwrap();
    for state in [TaskState::Working, TaskState::InputRequired] {
        storage
            .update_task_status_with_events("", id, "anonymous", TaskStatus::new(state), vec![])
            .await
            .unwrap();
    }
}

fn lambda_handler(
    storage: &InMemoryA2aStorage,
    idle: Option<std::time::Duration>,
) -> crate::LambdaA2aHandler {
    let mut cfg = turul_a2a::server::RuntimeConfig::default();
    cfg.idle_task_timeout = idle;
    crate::LambdaA2aHandler::builder()
        .executor(IdleExecutor)
        .storage(storage.clone())
        .runtime_config(cfg)
        .build()
        .expect("builds")
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scheduled_sweep_cancels_idle_client_held_tasks() {
    let (_push_storage, dispatcher, delivery) = build_stack().await;
    let storage = InMemoryA2aStorage::new();
    seed_input_required(&storage, "t-idle").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let handler = LambdaScheduledRecoveryHandler::new(dispatcher, delivery).with_idle_task_sweep(
        lambda_handler(&storage, Some(std::time::Duration::from_millis(50))),
    );
    let response = handler.run_sweep().await;

    assert_eq!(response.idle_tasks_canceled, 1);
    assert_eq!(response.idle_task_errors, 0);
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let task = storage
        .get_task("", "t-idle", "anonymous", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.status().unwrap().state().unwrap(), TaskState::Canceled);

    // Already terminal: the next tick cancels nothing.
    assert_eq!(handler.run_sweep().await.idle_tasks_canceled, 0);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn scheduled_sweep_without_idle_timeout_cancels_nothing() {
    let (_push_storage, dispatcher, delivery) = build_stack().await;
    let storage = InMemoryA2aStorage::new();
    seed_input_required(&storage, "t-idle").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let response = LambdaScheduledRecoveryHandler::new(dispatcher, delivery)
        .with_idle_task_sweep(lambda_handler(&storage, None))
        .run_sweep()
        .await;

    assert_eq!(response.idle_tasks_canceled, 0);
    let task = storage
        .get_task("", "t-idle", "anonymous", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::InputRequired
    );
}

/// A push transport on the current runtime; the test receivers speak plain HTTP.
fn push_transport() -> turul_a2a::push::PushTransport {
    let provider =
        std::sync::Arc::new(turul_http::tls::rustls::crypto::aws_lc_rs::default_provider());
    let tls = turul_http::tls::rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(turul_http::tls::rustls::RootCertStore::empty())
        .with_no_client_auth();
    let net = turul_rt::net::Net::current().expect("a runtime");
    turul_a2a::push::PushTransport::new(net, std::sync::Arc::new(tls)).expect("transport")
}
