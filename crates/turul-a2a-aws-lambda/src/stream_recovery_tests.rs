//! Tests for [`LambdaStreamRecoveryHandler`].
//!
//! Release-gate contract:
//!
//! - Valid marker + successful redispatch → no BatchItemFailure; one
//!   POST; marker deleted.
//! - `get_task → Ok(None)` (task deleted) → no BatchItemFailure, no
//!   POST, marker deleted.
//! - Transient storage error on `get_task` → BatchItemFailure with the record's SequenceNumber.
//! - Unparseable NEW_IMAGE → BatchItemFailure.
//! - Duplicate records (same `(tenant, task_id, event_sequence)`) → exactly one POST.
//! - Stream and scheduled worker racing on one marker → exactly one POST.
//! - Non-INSERT records (MODIFY / REMOVE) → skipped silently: no POST,
//!   marker kept.
//!
//! The tests run the full request-Lambda storage stack (in-memory,
//! opt-in enabled) plus a wiremock for push URLs, so the assertion
//! surface is the same as production behaviour — only the input
//! shape differs (synthetic `DynamoDbEvent` vs a real DDB stream).

use std::sync::Arc;

use async_trait::async_trait;
use aws_lambda_events::event::dynamodb::{Event as DynamoDbEvent, EventRecord, StreamRecord};
use chrono::{TimeZone, Utc};
use serde::Serialize;
use turul_a2a::push::delivery::{PushDeliveryConfig, PushDeliveryWorker};
use turul_a2a::push::{A2aPushDeliveryStore, PushDispatcher};
use turul_a2a::storage::{
    A2aAtomicStore, A2aPushNotificationStorage, A2aStorageError, A2aTaskStorage, InMemoryA2aStorage,
};
use turul_a2a::streaming::{StatusUpdatePayload, StreamEvent};
use turul_a2a_types::{Message, Task, TaskState, TaskStatus};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::stream_recovery::LambdaStreamRecoveryHandler;

/// Helper: build an in-memory storage with push dispatch enabled,
/// plus a dispatcher wired against it.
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
    cfg.claim_expiry = std::time::Duration::from_secs(30);
    cfg.max_payload_bytes = 64 * 1024;
    cfg.allow_insecure_urls = true;

    let worker = Arc::new(PushDeliveryWorker::new(
        delivery.clone(),
        cfg,
        None,
        "stream-recovery-test".into(),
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

/// Helper: seed a task + config and run an atomic terminal commit so a
/// pending-dispatch marker exists. Returns `(tenant, task_id, owner,
/// terminal_seq)`.
async fn seed_task_with_marker(
    storage: &Arc<InMemoryA2aStorage>,
    webhook_url: &str,
    task_id: &str,
) -> (String, String, String, u64) {
    let tenant = "t-stream";
    let owner = "owner-1";
    let ctx = "ctx-stream";

    let working = Task::new(task_id, TaskStatus::new(TaskState::Working)).with_context_id(ctx);
    A2aTaskStorage::create_task(storage.as_ref(), tenant, owner, working)
        .await
        .expect("seed");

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
    let terminal_evt = StreamEvent::StatusUpdate {
        status_update: StatusUpdatePayload {
            task_id: task_id.into(),
            context_id: ctx.into(),
            status: serde_json::to_value(&completed).unwrap(),
        },
    };
    let (_t, seqs) = storage
        .update_task_status_with_events(tenant, task_id, owner, completed, vec![terminal_evt])
        .await
        .expect("terminal commit");

    (tenant.into(), task_id.into(), owner.into(), seqs[0])
}

/// Helper: build a DDB stream INSERT record for a pending-dispatch
/// marker with the attribute shape that
/// `DynamoDbA2aStorage::update_task_status_with_events` writes.
/// Mirror of the DynamoDB backend's pending-dispatch row shape.
/// Serialising this via `serde_dynamo::to_item` produces the same
/// `serde_dynamo::Item` the AWS DDB Stream would deliver as NEW_IMAGE.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingRowImage<'a> {
    tenant: &'a str,
    task_id: &'a str,
    owner: &'a str,
    event_sequence: u64,
    recorded_at_micros: i64,
}

fn make_insert_record(
    tenant: &str,
    task_id: &str,
    owner: &str,
    event_sequence: u64,
    sequence_number: &str,
) -> EventRecord {
    let new_image: serde_dynamo::Item = serde_dynamo::to_item(PendingRowImage {
        tenant,
        task_id,
        owner,
        event_sequence,
        recorded_at_micros: 1,
    })
    .expect("serialize NEW_IMAGE");

    build_event_record(new_image, sequence_number, "INSERT")
}

/// Variant that omits a field or uses wrong types so NEW_IMAGE parses fail.
fn make_malformed_record(sequence_number: &str) -> EventRecord {
    // Only the `tenant` attribute — parser should fail on the first
    // missing required attribute.
    #[derive(Serialize)]
    struct OnlyTenant<'a> {
        tenant: &'a str,
    }
    let new_image: serde_dynamo::Item =
        serde_dynamo::to_item(OnlyTenant { tenant: "t" }).expect("serialize");
    build_event_record(new_image, sequence_number, "INSERT")
}

/// Shared builder for test `EventRecord` values. aws_lambda_events 1.0
/// made `EventRecord` and `StreamRecord` `#[non_exhaustive]`, so struct
/// expressions are no longer legal from downstream crates — build via
/// `Default::default()` and mutate.
fn build_event_record(
    new_image: serde_dynamo::Item,
    sequence_number: &str,
    event_name: &str,
) -> EventRecord {
    let mut change = StreamRecord::default();
    change.approximate_creation_date_time = Utc.timestamp_opt(0, 0).unwrap();
    change.new_image = new_image;
    change.sequence_number = Some(sequence_number.into());
    change.stream_view_type = Some(aws_lambda_events::event::dynamodb::StreamViewType::NewImage);

    let mut record = EventRecord::default();
    record.aws_region = "us-east-1".into();
    record.change = change;
    record.event_id = format!("evt-{sequence_number}");
    record.event_name = event_name.into();
    record
}

/// `DynamoDbEvent` is also `#[non_exhaustive]` in 1.0+ — wrap records
/// through `Default`.
fn event_with_records(records: Vec<EventRecord>) -> DynamoDbEvent {
    let mut e = DynamoDbEvent::default();
    e.records = records;
    e
}

/// Whether the pending-dispatch marker for `(task_id, seq)` is still stored.
async fn marker_present(delivery: &Arc<dyn A2aPushDeliveryStore>, task_id: &str, seq: u64) -> bool {
    delivery
        .list_stale_pending_dispatches(
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            64,
        )
        .await
        .expect("list markers")
        .iter()
        .any(|p| p.task_id == task_id && p.event_sequence == seq)
}

/// A receiver that must see exactly `posts` POSTs (checked on drop).
async fn receiver(posts: u64) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(posts)
        .mount(&mock)
        .await;
    mock
}

// ---------- Release-gate tests ----------

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn stream_success_path_fires_one_post_and_no_batch_failures() {
    // a valid INSERT triggers redispatch; dispatcher
    // fans out to the registered config; exactly one POST fires; no
    // BatchItemFailure surfaces.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock)
        .await;

    let (storage, dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, owner, seq) =
        seed_task_with_marker(&storage, &format!("{}/webhook", mock.uri()), "t-success").await;

    let handler = LambdaStreamRecoveryHandler::new(dispatcher);
    let event = event_with_records(vec![make_insert_record(
        &tenant, &task_id, &owner, seq, "seq-1",
    )]);
    let response = handler.handle_stream_event(event).await;

    assert!(
        response.batch_item_failures.is_empty(),
        "success path must not surface BatchItemFailure: {:?}",
        response.batch_item_failures
    );
    assert!(
        !marker_present(&delivery, &task_id, seq).await,
        "a delivered marker is deleted"
    );
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn stream_deleted_task_returns_success_and_deletes_marker() {
    // Task deleted between marker write and stream delivery → delete
    // marker, return success (NO BatchItemFailure).
    let mock = receiver(0).await;
    let (storage, dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, owner, seq) =
        seed_task_with_marker(&storage, &format!("{}/webhook", mock.uri()), "t-deleted").await;

    // Delete the task so get_task returns Ok(None).
    A2aTaskStorage::delete_task(storage.as_ref(), &tenant, &task_id, &owner)
        .await
        .expect("delete task");

    let handler = LambdaStreamRecoveryHandler::new(dispatcher);
    let event = event_with_records(vec![make_insert_record(
        &tenant, &task_id, &owner, seq, "seq-1",
    )]);
    let response = handler.handle_stream_event(event).await;

    assert!(
        response.batch_item_failures.is_empty(),
        "deleted task is a permanent signal — NO BatchItemFailure; got {:?}",
        response.batch_item_failures
    );

    // Marker must have been deleted.
    let pending = delivery
        .list_stale_pending_dispatches(
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
            16,
        )
        .await
        .expect("list");
    assert!(
        pending.iter().all(|p| p.task_id != task_id),
        "marker for deleted task must be removed; got {pending:?}"
    );
    assert_eq!(
        mock.received_requests().await.unwrap().len(),
        0,
        "nothing is delivered for a deleted task"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn stream_transient_storage_error_surfaces_batch_item_failure() {
    // transient storage error → BatchItemFailure
    // identified by the record's SequenceNumber.
    //
    // We wrap the in-memory task storage in a failing-once variant.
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

    let (storage, _dispatcher, _delivery) = build_stack().await;
    let (tenant, task_id, owner, seq) =
        seed_task_with_marker(&storage, "http://unused.invalid/webhook", "t-flaky").await;

    // Replace the task_storage inside a fresh dispatcher with a flaky wrapper.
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
    let delivery2: Arc<dyn A2aPushDeliveryStore> = storage.clone();
    let worker = Arc::new(PushDeliveryWorker::new(
        delivery2,
        cfg,
        None,
        "flaky-test".into(),
        push_transport(),
    ));
    let push_storage: Arc<dyn A2aPushNotificationStorage> = storage.clone();
    let dispatcher = Arc::new(PushDispatcher::new(
        worker,
        push_storage,
        flaky,
        crate::test_service(),
    ));

    let handler = LambdaStreamRecoveryHandler::new(dispatcher);
    let event = event_with_records(vec![make_insert_record(
        &tenant,
        &task_id,
        &owner,
        seq,
        "seq-flaky",
    )]);
    let response = handler.handle_stream_event(event).await;

    assert_eq!(
        response.batch_item_failures.len(),
        1,
        "transient get_task error must surface exactly one BatchItemFailure"
    );
    assert_eq!(
        response.batch_item_failures[0].item_identifier.as_deref(),
        Some("seq-flaky"),
        "BatchItemFailure must carry the record's SequenceNumber"
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn stream_unparseable_new_image_surfaces_batch_item_failure() {
    // malformed NEW_IMAGE → BatchItemFailure.
    let (_storage, dispatcher, _delivery) = build_stack().await;
    let handler = LambdaStreamRecoveryHandler::new(dispatcher);
    let event = event_with_records(vec![make_malformed_record("seq-malformed")]);
    let response = handler.handle_stream_event(event).await;

    assert_eq!(response.batch_item_failures.len(), 1);
    assert_eq!(
        response.batch_item_failures[0].item_identifier.as_deref(),
        Some("seq-malformed"),
    );
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn stream_non_insert_records_are_skipped() {
    // MODIFY / REMOVE records are skipped silently.
    let mock = receiver(0).await;
    let (storage, dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, owner, seq) =
        seed_task_with_marker(&storage, &format!("{}/webhook", mock.uri()), "t-mod").await;

    let handler = LambdaStreamRecoveryHandler::new(dispatcher);

    let mut record = make_insert_record(&tenant, &task_id, &owner, seq, "seq-mod");
    record.event_name = "MODIFY".into();
    let mut remove = make_insert_record(&tenant, &task_id, &owner, seq, "seq-rem");
    remove.event_name = "REMOVE".into();

    let event = event_with_records(vec![record, remove]);
    let response = handler.handle_stream_event(event).await;

    assert!(
        response.batch_item_failures.is_empty(),
        "non-INSERT records must be skipped silently"
    );
    assert!(
        marker_present(&delivery, &task_id, seq).await,
        "a skipped record leaves its marker for the scheduled worker"
    );
    assert_eq!(mock.received_requests().await.unwrap().len(), 0);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn stream_duplicate_inserts_produce_exactly_one_post() {
    // Duplicate stream records for the same (tenant, task_id,
    // event_sequence) — claim fencing yields exactly one POST.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock)
        .await;

    let (storage, dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, owner, seq) =
        seed_task_with_marker(&storage, &format!("{}/webhook", mock.uri()), "t-dupe").await;

    let handler = LambdaStreamRecoveryHandler::new(dispatcher);
    let event = event_with_records(vec![
        make_insert_record(&tenant, &task_id, &owner, seq, "seq-a"),
        make_insert_record(&tenant, &task_id, &owner, seq, "seq-b"),
    ]);
    let response = handler.handle_stream_event(event).await;

    assert!(
        response.batch_item_failures.is_empty(),
        "duplicate records must not surface BatchItemFailure: {:?}",
        response.batch_item_failures
    );
    assert!(!marker_present(&delivery, &task_id, seq).await);
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    // wiremock's `expect(1)` assertion fires on Drop.
    drop(mock);
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn stream_and_scheduler_racing_on_one_marker_post_once() {
    // The stream worker and the scheduled sweep pick up the same
    // marker at the same moment. Claim fencing lets exactly one of them
    // deliver; neither reports a failure and the marker ends deleted.
    use crate::scheduled_recovery::{
        LambdaScheduledRecoveryConfig, LambdaScheduledRecoveryHandler,
    };

    let mock = receiver(1).await;
    let (storage, dispatcher, delivery) = build_stack().await;
    let (tenant, task_id, owner, seq) =
        seed_task_with_marker(&storage, &format!("{}/webhook", mock.uri()), "t-race").await;

    let stream = LambdaStreamRecoveryHandler::new(dispatcher.clone());
    let scheduled = LambdaScheduledRecoveryHandler::new(dispatcher, delivery.clone()).with_config(
        LambdaScheduledRecoveryConfig {
            stale_cutoff: std::time::Duration::ZERO,
            stale_markers_limit: 16,
            reclaimable_claims_limit: 16,
        },
    );
    let event = event_with_records(vec![make_insert_record(
        &tenant, &task_id, &owner, seq, "seq-race",
    )]);
    let (stream_resp, sweep) =
        tokio::join!(stream.handle_stream_event(event), scheduled.run_sweep());

    assert!(stream_resp.batch_item_failures.is_empty());
    assert_eq!(sweep.stale_markers_transient_errors, 0, "{sweep:?}");
    assert!(sweep.errors.is_empty(), "{sweep:?}");
    assert!(!marker_present(&delivery, &task_id, seq).await);
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    drop(mock);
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
