//! A2aServer builder and runtime.

pub mod in_flight;
#[doc(hidden)]
pub mod liveness;
pub use liveness::IdleSweep;
pub mod obs;
mod service;
mod shutdown;
pub mod spawn;
pub use service::Service;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use turul_rt_core::TaskScope;

use crate::error::A2aError;
use crate::executor::AgentExecutor;
use crate::http::A2aHandler;
use crate::middleware::{A2aMiddleware, MiddlewareStack, SecurityContribution};
use crate::router::AppState;
use crate::storage::{
    A2aAtomicStore, A2aPushNotificationStorage, A2aTaskStorage, InMemoryA2aStorage,
};
use crate::streaming::TaskEventBroker;
use turul_http::{Acceptor, Handler};

// ---------------------------------------------------------------------------
// Runtime configuration
// ---------------------------------------------------------------------------

/// Runtime tuning knobs for advanced task lifecycle behaviors.
///
/// Groups: blocking-send two-deadline timeouts
/// (`blocking_task_timeout`, `timeout_abort_grace`); cancellation
/// handler grace / poll intervals, abort grace and cross-instance
/// cancel-marker poll interval (`cancel_handler_*`, `cancel_abort_grace`,
/// `cross_instance_cancel_poll_interval`); executor liveness
/// (`executor_lease_ttl`, `executor_stall_timeout`); idle client-held
/// task cancellation (`idle_task_timeout`); push delivery tuning
/// (`push_*`, `allow_insecure_push_urls`).
///
/// Exposed publicly so tests and advanced consumers can construct
/// [`crate::router::AppState`] directly (e.g., router/transport-level
/// integration tests). The `#[non_exhaustive]` marker reserves the right
/// to add fields in patch releases; callers should use
/// [`RuntimeConfig::default()`] as the construction base and modify
/// specific fields rather than struct-literal construction.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RuntimeConfig {
    /// Soft deadline of a blocking send: how long it waits for the executor to reach a terminal or interrupted state before tripping its cancellation token. Default 30 seconds.
    pub blocking_task_timeout: Duration,
    /// Time an executor gets to exit after a blocking send's soft deadline or the stall watchdog trips its token, before it is aborted. Default 5 seconds.
    pub timeout_abort_grace: Duration,
    /// Longest the cancel handler waits for the executor to commit its own terminal before it commits CANCELED itself. Default 5 seconds.
    pub cancel_handler_grace: Duration,
    /// The class executors run in unless [`AgentExecutor::task_class`](crate::executor::AgentExecutor::task_class) says otherwise: `User` (the default) or `Cpu`.
    pub executor_class: turul_rt_core::TaskClass,
    /// How often the cancel handler, and a blocking send whose executor was cancelled, re-read the task while waiting for a terminal. Default 100 milliseconds.
    pub cancel_handler_poll_interval: Duration,
    /// Delay between a cancel tripping an executor's token and aborting the executor if it has committed no terminal. Default 5 seconds.
    pub cancel_abort_grace: Duration,
    /// How often an instance polls the store for cancel markers that other instances wrote for its in-flight executors. Default 1 second.
    pub cross_instance_cancel_poll_interval: Duration,

    /// Executor lease time-to-live, or `None` to disable the lease. See
    /// [`A2aServerBuilder::executor_lease`].
    pub executor_lease_ttl: Option<Duration>,

    /// Longest an executor may go without progress before the stall
    /// watchdog fails its task, or `None` to disable the watchdog. See
    /// [`A2aServerBuilder::executor_stall_timeout`].
    pub executor_stall_timeout: Option<Duration>,

    /// How long a task may wait in INPUT_REQUIRED or AUTH_REQUIRED
    /// before it is cancelled, or `None` to keep it until its client
    /// cancels it. See [`A2aServerBuilder::idle_task_timeout`].
    pub idle_task_timeout: Option<Duration>,

    /// Total delivery attempts per push config and event, the first included. Default 8.
    pub push_max_attempts: usize,
    /// Retry delay after the first failed attempt; each later delay doubles, up to `push_backoff_cap`. Default 2 seconds.
    pub push_backoff_base: Duration,
    /// Upper bound on a single retry delay before jitter. Default 60 seconds.
    pub push_backoff_cap: Duration,
    /// Fraction of each retry delay randomly added or subtracted. Default 0.25.
    pub push_backoff_jitter: f32,
    /// Bound on a whole delivery request: connect, send and full response. Default 30 seconds.
    pub push_request_timeout: Duration,
    /// Bound on establishing the connection to the receiver. Default 5 seconds.
    pub push_connect_timeout: Duration,
    /// Longest a delivery request waits on the receiver while nothing arrives. Default 30 seconds.
    pub push_read_timeout: Duration,
    /// How long a delivery claim holds an event and config pair before another instance may reclaim it. Default 600 seconds.
    pub push_claim_expiry: Duration,
    /// How long a push config confirmed present is trusted before storage is read again. Default zero, which re-reads before every attempt.
    pub push_config_cache_ttl: Duration,
    /// How long a failed-delivery record is kept after delivery gives up. Default 7 days.
    pub push_failed_delivery_retention: Duration,
    /// Largest request body in bytes that is delivered; a larger one is given up without a POST. Default 1 MiB.
    pub push_max_payload_bytes: usize,
    /// Whether `http://` push URLs and private or loopback addresses are allowed; for local development only. Default `false`.
    pub allow_insecure_push_urls: bool,

    /// Interval between reclaim-and-redispatch sweeps.
    /// The server background task enumerates expired-but-non-terminal
    /// claim rows via
    /// [`crate::push::A2aPushDeliveryStore::list_reclaimable_claims`]
    /// and drives each through
    /// [`crate::push::PushDispatcher::redispatch_one`]. Shorter
    /// cadence recovers stuck rows faster but increases steady-state
    /// load; default 60s balances recovery latency against scan cost.
    pub push_reclaim_sweep_interval: Duration,

    /// Max reclaimable rows to pull per sweep tick. The sweeper
    /// paginates: each tick fetches up to this many rows, redispatches
    /// them, and returns. The next tick picks up any remainder.
    pub push_reclaim_sweep_batch: usize,

    /// Interval for the opt-in retention-maintenance loop, or `None` to
    /// disable it. When `Some`, `build()` spawns a background
    /// task that calls `cleanup_expired` on the event store on this
    /// cadence to reap expired events and tasks. `None` (default) means
    /// no maintenance loop runs — the server never deletes on a timer.
    ///
    /// Serverless deployments (AWS Lambda) leave this `None`: there is
    /// no persistent process to host the loop. They invoke
    /// `cleanup_expired` from a discrete scheduled handler instead.
    pub maintenance_interval: Option<Duration>,

    /// Whether this runtime can honour
    /// `SendMessageConfiguration.return_immediately = true`.
    ///
    /// `true` (default) — the runtime keeps the process alive after
    /// the HTTP response returns so spawned executors run to
    /// completion. Every long-lived host (`A2aServer::run`, ECS,
    /// Fargate, AppRunner, Kubernetes, bare VM) sets this.
    ///
    /// `false` — the runtime cannot guarantee post-return execution;
    /// `core_send_message` rejects `return_immediately = true` with
    /// `A2aError::UnsupportedOperation` before any storage write. The
    /// AWS Lambda adapter sets this.
    ///
    /// # Override policy
    ///
    /// This field is an escape hatch for tests and advanced internal
    /// consumers that construct [`crate::router::AppState`] directly.
    /// **It is not an adopter surface.** Do not set it to `true` on a
    /// runtime that cannot actually guarantee post-return execution —
    /// the guard exists to prevent silent executor orphaning.
    ///
    /// On Lambda, wire a durable executor queue with
    /// `LambdaA2aServerBuilder::with_durable_executor` (or
    /// `with_sqs_return_immediately`) in `turul-a2a-aws-lambda`; supplying
    /// the queue is what turns this flag back on. Do not flip the flag
    /// directly.
    pub supports_return_immediately: bool,
    /// `max-age` of the `Cache-Control` header on agent card responses
    /// (the well-known card and the extended card). Set it to how long a
    /// client may reuse the card before revalidating with its `ETag`.
    pub agent_card_max_age: Duration,
}

impl Default for RuntimeConfig {
    /// Push delivery defaults are those of
    /// [`crate::push::delivery::PushDeliveryConfig::default`].
    fn default() -> Self {
        let push = crate::push::delivery::PushDeliveryConfig::default();
        Self {
            blocking_task_timeout: Duration::from_secs(30),
            timeout_abort_grace: Duration::from_secs(5),
            cancel_handler_grace: Duration::from_secs(5),
            cancel_handler_poll_interval: Duration::from_millis(100),
            cancel_abort_grace: Duration::from_secs(5),
            cross_instance_cancel_poll_interval: Duration::from_secs(1),
            executor_lease_ttl: None,
            executor_stall_timeout: None,
            idle_task_timeout: None,
            agent_card_max_age: Duration::from_secs(300),
            executor_class: turul_rt_core::TaskClass::User,
            push_max_attempts: push.max_attempts as usize,
            push_backoff_base: push.backoff_base,
            push_backoff_cap: push.backoff_cap,
            push_backoff_jitter: push.backoff_jitter,
            push_request_timeout: push.request_timeout,
            push_connect_timeout: push.connect_timeout,
            push_read_timeout: push.read_timeout,
            push_claim_expiry: push.claim_expiry,
            push_config_cache_ttl: push.config_cache_ttl,
            push_failed_delivery_retention: push.failed_delivery_retention,
            push_max_payload_bytes: push.max_payload_bytes,
            allow_insecure_push_urls: push.allow_insecure_urls,
            push_reclaim_sweep_interval: Duration::from_secs(60),
            push_reclaim_sweep_batch: 64,
            maintenance_interval: None,
            supports_return_immediately: true,
        }
    }
}

/// The HTTP settings when none are given: a request may run as long as a blocking send may,
/// with 10 s to spare, so that the send answers before it is cut off.
#[allow(clippy::field_reassign_with_default)] // `Config` is non-exhaustive
fn default_http_config(runtime: &RuntimeConfig) -> turul_http::hyper::Config {
    let mut config = turul_http::hyper::Config::default();
    config.request_timeout = Some(
        runtime
            .blocking_task_timeout
            .saturating_add(runtime.timeout_abort_grace)
            .saturating_add(Duration::from_secs(10)),
    );
    config
}

/// Builder for configuring and running an A2A server.
pub struct A2aServerBuilder {
    executor: Option<Arc<dyn AgentExecutor>>,
    task_storage: Option<Arc<dyn A2aTaskStorage>>,
    push_storage: Option<Arc<dyn A2aPushNotificationStorage>>,
    event_store: Option<Arc<dyn crate::storage::A2aEventStore>>,
    atomic_store: Option<Arc<dyn A2aAtomicStore>>,
    cancellation_supervisor: Option<Arc<dyn crate::storage::A2aCancellationSupervisor>>,
    push_delivery_store: Option<Arc<dyn crate::push::A2aPushDeliveryStore>>,
    push_transport: Option<crate::push::PushTransport>,
    bind_addr: SocketAddr,
    middleware: Vec<Arc<dyn A2aMiddleware>>,
    runtime_config: RuntimeConfig,
    outbound_url_validator: Option<crate::push::ssrf::OutboundUrlValidator>,
    routes: Vec<(String, Arc<dyn Handler>)>,
    max_request_bytes: usize,
    http_config: Option<turul_http::hyper::Config>,
    shutdown_grace: Duration,
}

impl A2aServerBuilder {
    /// Creates a builder with default settings, bound to `0.0.0.0:3000`.
    pub fn new() -> Self {
        Self {
            executor: None,
            task_storage: None,
            push_storage: None,
            event_store: None,
            atomic_store: None,
            cancellation_supervisor: None,
            push_delivery_store: None,
            push_transport: None,
            bind_addr: ([0, 0, 0, 0], 3000).into(),
            middleware: vec![],
            runtime_config: RuntimeConfig::default(),
            outbound_url_validator: None,
            routes: Vec::new(),
            max_request_bytes: crate::http::DEFAULT_MAX_REQUEST_BYTES,
            http_config: None,
            shutdown_grace: Duration::from_secs(30),
        }
    }

    /// Serve `handler` at exactly `path`, ahead of the protocol's own routes. It gets the
    /// request as it arrived: no version check and no authentication. `build()` refuses a path
    /// that does not begin with `/`, that is already registered, or that the protocol owns.
    pub fn route(mut self, path: impl Into<String>, handler: impl Handler) -> Self {
        self.routes.push((path.into(), Arc::new(handler)));
        self
    }

    /// The largest request body accepted on the protocol's routes. 2 MiB unless set.
    pub fn max_request_bytes(mut self, limit: usize) -> Self {
        self.max_request_bytes = limit;
        self
    }

    /// Settings of the HTTP server that [`A2aServer::serve`] and [`A2aServer::run`] start.
    pub fn http_config(mut self, config: turul_http::hyper::Config) -> Self {
        self.http_config = Some(config);
        self
    }

    /// How long [`RunningA2aServer::shutdown`] lets sends and executors finish before it
    /// cancels them. 30 seconds unless set.
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    // -----------------------------------------------------------------
    // Runtime-config setters.
    //
    // Each setter updates the internal [`RuntimeConfig`] and returns
    // `self`. Defaults are in [`RuntimeConfig::default`].
    // -----------------------------------------------------------------

    /// Soft timeout for blocking `SendMessage` requests. On expiry the
    /// framework trips the executor's cancellation token and waits up to
    /// [`Self::timeout_abort_grace`] for cooperative exit.
    pub fn blocking_task_timeout(mut self, d: Duration) -> Self {
        self.runtime_config.blocking_task_timeout = d;
        self
    }

    /// Grace window between soft cancellation and hard `JoinHandle::abort()`.
    pub fn timeout_abort_grace(mut self, d: Duration) -> Self {
        self.runtime_config.timeout_abort_grace = d;
        self
    }

    /// How long the `CancelTask` handler waits for cancellation to resolve
    /// before force-committing CANCELED itself. It does not bound how long
    /// the executor may keep running; see [`Self::cancel_abort_grace`].
    pub fn cancel_handler_grace(mut self, d: Duration) -> Self {
        self.runtime_config.cancel_handler_grace = d;
        self
    }

    /// How long an executor may keep running after a cancel trips its
    /// cancellation token, on this instance or through the cross-instance
    /// poller, before it is aborted. An executor that has committed its
    /// own terminal state by then is left to finish its cleanup. Default
    /// 5 seconds. Independent of [`Self::cancel_handler_grace`].
    pub fn cancel_abort_grace(mut self, d: Duration) -> Self {
        self.runtime_config.cancel_abort_grace = d;
        self
    }

    /// Poll interval used inside the `CancelTask` handler's grace window to
    /// re-read task state from storage.
    pub fn cancel_handler_poll_interval(mut self, d: Duration) -> Self {
        self.runtime_config.cancel_handler_poll_interval = d;
        self
    }

    /// Enable the executor lease: each task stamps an expiry of
    /// `now + ttl` when its turn starts, this server renews the expiry
    /// every `ttl / 3` while the executor is in flight, and every server
    /// with the lease enabled fails tasks whose expiry has passed with
    /// `FAILED`. A task whose server died is failed between `ttl` and
    /// `2 * ttl` after its last renewal. Off by default; without it no
    /// lease is written, renewed or reaped. `build()` rejects a zero
    /// `ttl`, and rejects the lease when no turul-rt runtime is current.
    ///
    /// Operator contract:
    ///
    /// - Every instance that runs executors against one store must use
    ///   the same `ttl`, or enable none. An instance without the lease
    ///   writes none, so its tasks are never reaped.
    /// - Instance clocks must agree to within `ttl / 3`: the expiry is
    ///   written and compared in application time.
    /// - An instance paused for longer than `ttl` loses its tasks: peers
    ///   fail them and the resumed executors find their sinks closed.
    ///   Choose `ttl` above the worst expected pause.
    /// - The reaper is one store-wide query per `ttl` per instance: a
    ///   consistent-read `Scan` on DynamoDB, a `SELECT` on SQL.
    /// - SQL stores need the `lease_expires_at` column on `a2a_tasks`
    ///   before the lease is enabled; stores are re-created, not
    ///   migrated.
    pub fn executor_lease(mut self, ttl: Duration) -> Self {
        self.runtime_config.executor_lease_ttl = Some(ttl);
        self
    }

    /// Enable the stall watchdog: an executor that makes no progress for
    /// `timeout` has its task failed with `FAILED` and is then aborted
    /// after [`Self::timeout_abort_grace`]. Progress is any event the
    /// executor's sink commits and
    /// [`EventSink::heartbeat`](crate::event_sink::EventSink::heartbeat),
    /// so an executor doing long silent work must call `heartbeat` at
    /// least once per `timeout`. An executor is not policed while its
    /// latest committed status is `INPUT_REQUIRED` or `AUTH_REQUIRED`
    /// (it is watched again once it returns to `WORKING`), or once its
    /// cancellation token is tripped. Off by default. `build()` rejects a zero
    /// `timeout`, and rejects the watchdog when no turul-rt runtime is
    /// current.
    pub fn executor_stall_timeout(mut self, timeout: Duration) -> Self {
        self.runtime_config.executor_stall_timeout = Some(timeout);
        self
    }

    /// The class executors run in unless
    /// [`AgentExecutor::task_class`](crate::executor::AgentExecutor::task_class) answers for
    /// the message: `User` (the default) or `Cpu`. `build()` refuses any other.
    pub fn executor_class(mut self, class: turul_rt_core::TaskClass) -> Self {
        self.runtime_config.executor_class = class;
        self
    }

    /// Cancel tasks left waiting on their client: a task whose status has
    /// been INPUT_REQUIRED or AUTH_REQUIRED for longer than `timeout` is
    /// committed `CANCELED` with an agent-role reason message, after which
    /// it expires under the storage backend's task retention like any
    /// terminal task. If its executor is still running in this process,
    /// the executor is cancelled and aborted after
    /// [`Self::cancel_abort_grace`]. Off by default.
    ///
    /// Each server sweeps the whole store once at startup and then every
    /// `timeout / 4`, so a task is cancelled between `timeout` and
    /// `1.25 * timeout` after its last status change. A client message
    /// that lands in the same storage round trip as the sweep's commit is
    /// lost to the cancel. On DynamoDB each sweep scans the tasks table.
    /// `build()` rejects a zero `timeout`, and rejects the option when no
    /// turul-rt runtime is current.
    pub fn idle_task_timeout(mut self, timeout: Duration) -> Self {
        self.runtime_config.idle_task_timeout = Some(timeout);
        self
    }

    /// How long a client may reuse an agent card before revalidating:
    /// the `max-age` of the card responses' `Cache-Control`. Default
    /// 5 minutes.
    pub fn agent_card_max_age(mut self, max_age: Duration) -> Self {
        self.runtime_config.agent_card_max_age = max_age;
        self
    }

    /// How often the in-flight supervisor batch-polls the cancel marker
    /// across in-flight tasks for cross-instance cancel propagation.
    pub fn cross_instance_cancel_poll_interval(mut self, d: Duration) -> Self {
        self.runtime_config.cross_instance_cancel_poll_interval = d;
        self
    }

    /// Maximum retry attempts (including first) per push delivery.
    pub fn push_max_attempts(mut self, n: usize) -> Self {
        self.runtime_config.push_max_attempts = n;
        self
    }

    /// Base delay before the second push attempt; doubles up to
    /// [`Self::push_backoff_cap`].
    pub fn push_backoff_base(mut self, d: Duration) -> Self {
        self.runtime_config.push_backoff_base = d;
        self
    }

    /// Maximum single-wait in the push retry schedule.
    pub fn push_backoff_cap(mut self, d: Duration) -> Self {
        self.runtime_config.push_backoff_cap = d;
        self
    }

    /// Jitter fraction applied to push retry waits.
    pub fn push_backoff_jitter(mut self, j: f32) -> Self {
        self.runtime_config.push_backoff_jitter = j;
        self
    }

    /// Total per-request timeout for a push POST: connect, send and
    /// the full response.
    pub fn push_request_timeout(mut self, d: Duration) -> Self {
        self.runtime_config.push_request_timeout = d;
        self
    }

    /// Connect-phase timeout for a push POST.
    pub fn push_connect_timeout(mut self, d: Duration) -> Self {
        self.runtime_config.push_connect_timeout = d;
        self
    }

    /// Longest the push POST waits for the receiver's response with
    /// nothing arriving — the status line and headers, then each read
    /// of the body. A receiver that accepts the connection and stalls
    /// fails the attempt with a `Timeout` error class after this long,
    /// independent of [`Self::push_connect_timeout`]; the attempt as a
    /// whole stays bounded by [`Self::push_request_timeout`].
    pub fn push_read_timeout(mut self, d: Duration) -> Self {
        self.runtime_config.push_read_timeout = d;
        self
    }

    /// Claim expiry for the push delivery claim table. Must exceed the
    /// retry horizon implied by `push_max_attempts` + `push_backoff_cap`;
    /// the push-delivery builder validates this on `build()`.
    pub fn push_claim_expiry(mut self, d: Duration) -> Self {
        self.runtime_config.push_claim_expiry = d;
        self
    }

    /// How long the delivery worker trusts that a push config still
    /// exists without re-reading storage. Before each POST attempt the
    /// worker checks that the config and task still exist and abandons
    /// the delivery if either is gone; a config found present is
    /// trusted for this long. Default `Duration::ZERO`: re-read before
    /// every attempt, so a deletion made anywhere stops delivery at the
    /// next attempt.
    ///
    /// With a non-zero TTL, deleting a push config through this server
    /// drops the cached entries for its task at once, but a deletion
    /// made through another instance (or another Lambda function) can
    /// be followed by POSTs for up to the TTL, which A2A v1.0.1 §3.1.10
    /// ("No further notifications will be sent to the configured
    /// webhook after deletion") does not allow. Only set it for a
    /// single-instance deployment.
    pub fn push_config_cache_ttl(mut self, d: Duration) -> Self {
        self.runtime_config.push_config_cache_ttl = d;
        self
    }

    /// The minimum time a failed push delivery stays listed by
    /// `list_failed_deliveries` after it gives up. Default 7 days;
    /// values above
    /// [`MAX_FAILED_DELIVERY_RETENTION`](crate::push::delivery::MAX_FAILED_DELIVERY_RETENTION)
    /// (1000 years) are
    /// clamped to it.
    ///
    /// On the SQL and in-memory backends the record is removed only
    /// when the storage cleanup entry point (`cleanup_expired`, run by
    /// [`Self::maintenance`] or a scheduled handler) runs after the
    /// retention has passed; without it the record is kept. On DynamoDB
    /// `cleanup_expired` does not remove it: the record's `ttl`
    /// attribute is set to the end of the retention and the table's TTL
    /// expires it.
    pub fn push_failed_delivery_retention(mut self, d: Duration) -> Self {
        self.runtime_config.push_failed_delivery_retention = d;
        self
    }

    /// Maximum serialized Task body size for a push POST.
    pub fn push_max_payload_bytes(mut self, bytes: usize) -> Self {
        self.runtime_config.push_max_payload_bytes = bytes;
        self
    }

    /// Dev-only escape hatch: permit `http://` webhook URLs AND bypass the
    /// private-IP blocklist. Required for localhost wiremock testing.
    /// Default false.
    pub fn allow_insecure_push_urls(mut self, allow: bool) -> Self {
        self.runtime_config.allow_insecure_push_urls = allow;
        self
    }

    /// Operator allowlist for push webhook URLs.
    ///
    /// Called with each webhook URL on every delivery attempt, before
    /// DNS resolution. Returning `Err` refuses the delivery: nothing is
    /// resolved or POSTed, and the delivery is recorded as a failed
    /// delivery with error class `SSRFBlocked`. The reason string is
    /// not persisted. Runs in addition to the built-in scheme and
    /// private-address checks, not instead of them. Takes effect only
    /// when push delivery is wired (`push_delivery_store`).
    pub fn outbound_url_validator(
        mut self,
        validator: crate::push::ssrf::OutboundUrlValidator,
    ) -> Self {
        self.outbound_url_validator = Some(validator);
        self
    }

    /// Interval between reclaim-and-redispatch sweeps. Default 60s.
    pub fn push_reclaim_sweep_interval(mut self, d: Duration) -> Self {
        self.runtime_config.push_reclaim_sweep_interval = d;
        self
    }

    /// Max rows pulled per reclaim sweep tick. Default 64.
    pub fn push_reclaim_sweep_batch(mut self, n: usize) -> Self {
        self.runtime_config.push_reclaim_sweep_batch = n;
        self
    }

    /// Enable the opt-in retention-maintenance loop.
    ///
    /// `build()` spawns a background task that calls
    /// `cleanup_expired` on the storage backend every `interval`. Each
    /// call also removes failed push-delivery records past
    /// [`Self::push_failed_delivery_retention`].
    /// Disabled by default — without this call the server never deletes
    /// on a timer.
    ///
    /// The TTL window is configured on the storage backend itself (its
    /// retention config); this method only sets the cadence at which the
    /// backend's reaper is invoked. A backend with no retention configured
    /// reaps nothing even when this loop runs.
    ///
    /// Only terminal tasks expire: a task that is still `SUBMITTED`,
    /// `WORKING` or client-held is never reaped, however old.
    pub fn maintenance(mut self, interval: Duration) -> Self {
        self.runtime_config.maintenance_interval = Some(interval);
        self
    }

    /// Sets the executor that handles incoming messages; `build` requires one.
    pub fn executor(mut self, executor: impl AgentExecutor + 'static) -> Self {
        self.executor = Some(Arc::new(executor));
        self
    }

    /// Set all storage from a single backend instance.
    ///
    /// This is the **preferred** method — a single struct implementing all storage
    /// traits guarantees the same-backend requirement. Works with any
    /// backend: `InMemoryA2aStorage`, `SqliteA2aStorage`, `PostgresA2aStorage`,
    /// `DynamoDbA2aStorage`, etc.
    ///
    /// Note: `.storage()` wires storage traits only. It does
    /// **not** auto-register the storage as a push-delivery store, even if the
    /// backend happens to implement [`crate::push::A2aPushDeliveryStore`]. To
    /// opt in to push delivery, call [`Self::push_delivery_store`] explicitly
    /// and call `with_push_dispatch_enabled(true)` on the storage instance
    /// before passing it here. Non-push deployments need neither.
    pub fn storage<S>(mut self, storage: S) -> Self
    where
        S: A2aTaskStorage
            + A2aPushNotificationStorage
            + crate::storage::A2aEventStore
            + A2aAtomicStore
            + crate::storage::A2aCancellationSupervisor
            + Clone
            + 'static,
    {
        self.task_storage = Some(Arc::new(storage.clone()));
        self.push_storage = Some(Arc::new(storage.clone()));
        self.event_store = Some(Arc::new(storage.clone()));
        self.atomic_store = Some(Arc::new(storage.clone()));
        self.cancellation_supervisor = Some(Arc::new(storage));
        self
    }

    /// Set the cancellation supervisor individually. Prefer `.storage()`
    /// so a single backend implements every storage trait. Consumed by
    /// the `:cancel` handler for cross-instance marker reads.
    pub fn cancellation_supervisor(
        mut self,
        supervisor: impl crate::storage::A2aCancellationSupervisor + 'static,
    ) -> Self {
        self.cancellation_supervisor = Some(Arc::new(supervisor));
        self
    }

    /// Set task storage individually. Prefer `.storage()` so a single
    /// backend implements every storage trait.
    pub fn task_storage(mut self, storage: impl A2aTaskStorage + 'static) -> Self {
        self.task_storage = Some(Arc::new(storage));
        self
    }

    /// Set push notification storage individually. Prefer `.storage()`
    /// so a single backend implements every storage trait.
    pub fn push_storage(mut self, storage: impl A2aPushNotificationStorage + 'static) -> Self {
        self.push_storage = Some(Arc::new(storage));
        self
    }

    /// Set event store individually. Prefer `.storage()` so a single
    /// backend implements every storage trait.
    pub fn event_store(mut self, store: impl crate::storage::A2aEventStore + 'static) -> Self {
        self.event_store = Some(Arc::new(store));
        self
    }

    /// Set atomic store individually. Prefer `.storage()` so a single
    /// backend implements every storage trait.
    pub fn atomic_store(mut self, store: impl A2aAtomicStore + 'static) -> Self {
        self.atomic_store = Some(Arc::new(store));
        self
    }

    /// Set the push delivery claim store individually.
    ///
    /// Required when push-notification delivery is enabled in the
    /// deployment: `.storage()` does not register it, so pass the
    /// backend here explicitly. The builder rejects configurations where
    /// the atomic store and the push delivery store come from different
    /// backends.
    pub fn push_delivery_store(
        mut self,
        store: impl crate::push::A2aPushDeliveryStore + 'static,
        transport: crate::push::PushTransport,
    ) -> Self {
        self.push_delivery_store = Some(Arc::new(store));
        self.push_transport = Some(transport);
        self
    }

    /// Sets the address `run` and `bind` listen on. Defaults to `0.0.0.0:3000`.
    pub fn bind(mut self, addr: impl Into<SocketAddr>) -> Self {
        self.bind_addr = addr.into();
        self
    }

    /// Add auth middleware. Multiple calls stack (AND semantics).
    /// Use `AnyOfMiddleware` for OR semantics.
    pub fn middleware(mut self, mw: Arc<dyn A2aMiddleware>) -> Self {
        self.middleware.push(mw);
        self
    }

    /// Validates the configuration and builds the server.
    ///
    /// Omitted storage defaults to a shared in-memory backend. Starts the
    /// background loops the runtime configuration enables.
    ///
    /// # Errors
    ///
    /// Returns `A2aError::Internal` when no executor is set, a lease, stall or
    /// idle timeout is zero, the push reclaim sweep or maintenance interval is zero, no turul-rt
    /// runtime is current, the storage
    /// backends differ, push delivery and the atomic store's push dispatch
    /// disagree, `push_claim_expiry` does not exceed the push retry horizon, or
    /// middleware contributions define the same security scheme differently.
    /// Returns `A2aError::InvalidRequest` when the agent card references a
    /// security scheme it does not declare.
    pub fn build(self) -> Result<A2aServer, A2aError> {
        let executor = self
            .executor
            .ok_or(A2aError::Internal("executor is required".into()))?;

        for middleware in &self.middleware {
            middleware.check_runtime()?;
        }
        let liveness = &self.runtime_config;
        if !matches!(
            liveness.executor_class,
            turul_rt_core::TaskClass::User | turul_rt_core::TaskClass::Cpu
        ) {
            return Err(A2aError::Internal(
                "executor_class must be User or Cpu".into(),
            ));
        }
        if liveness.executor_lease_ttl.is_some_and(|d| d.is_zero()) {
            return Err(A2aError::Internal(
                "executor_lease ttl must be greater than zero".into(),
            ));
        }
        if liveness.executor_stall_timeout.is_some_and(|d| d.is_zero()) {
            return Err(A2aError::Internal(
                "executor_stall_timeout must be greater than zero".into(),
            ));
        }
        if liveness.idle_task_timeout.is_some_and(|d| d.is_zero()) {
            return Err(A2aError::Internal(
                "idle_task_timeout must be greater than zero".into(),
            ));
        }
        if self.runtime_config.push_reclaim_sweep_interval.is_zero() {
            return Err(A2aError::Internal(
                "push_reclaim_sweep_interval must be greater than zero".into(),
            ));
        }
        if self
            .runtime_config
            .maintenance_interval
            .is_some_and(|d| d.is_zero())
        {
            return Err(A2aError::Internal(
                "maintenance interval must be greater than zero".into(),
            ));
        }
        check_routes(&self.routes)?;
        let runtime = turul_rt_core::RuntimeHandle::try_current().ok_or_else(|| {
            A2aError::Internal("call build() from within a turul-rt runtime".into())
        })?;
        let (scope, service) = Service::on(runtime);

        let default_storage = InMemoryA2aStorage::new();
        let task_storage = self
            .task_storage
            .unwrap_or_else(|| Arc::new(default_storage.clone()));
        let push_storage = self
            .push_storage
            .unwrap_or_else(|| Arc::new(default_storage.clone()));
        let event_store: Arc<dyn crate::storage::A2aEventStore> = self
            .event_store
            .unwrap_or_else(|| Arc::new(default_storage.clone()));
        let atomic_store: Arc<dyn A2aAtomicStore> = self
            .atomic_store
            .unwrap_or_else(|| Arc::new(default_storage.clone()));
        let cancellation_supervisor: Arc<dyn crate::storage::A2aCancellationSupervisor> = self
            .cancellation_supervisor
            .unwrap_or_else(|| Arc::new(default_storage.clone()));
        let push_delivery_store: Option<Arc<dyn crate::push::A2aPushDeliveryStore>> =
            self.push_delivery_store;

        // Same-backend enforcement: all storage traits must share the same backend.
        let task_backend = task_storage.backend_name();
        let push_backend = push_storage.backend_name();
        let event_backend = event_store.backend_name();
        let atomic_backend = atomic_store.backend_name();
        let supervisor_backend = cancellation_supervisor.backend_name();
        if task_backend != push_backend
            || task_backend != event_backend
            || task_backend != atomic_backend
            || task_backend != supervisor_backend
        {
            return Err(A2aError::Internal(format!(
                "Storage backend mismatch: task={task_backend}, push={push_backend}, \
                 event={event_backend}, atomic={atomic_backend}, \
                 cancellation_supervisor={supervisor_backend}. \
                 All storage traits must share one backend so atomic commits span them."
            )));
        }

        // Push-dispatch consistency: the atomic store's
        // opt-in flag and the presence of `push_delivery_store` MUST
        // agree. Both-true = push fully wired; both-false = non-push
        // deployment. The mixed cases are build errors — one orphans a
        // load-bearing marker table without a consumer, the other
        // wires a dispatcher that will never receive durable markers.
        match (
            push_delivery_store.is_some(),
            atomic_store.push_dispatch_enabled(),
        ) {
            (true, true) | (false, false) => {}
            (true, false) => {
                return Err(A2aError::Internal(
                    "push_delivery_store wired but atomic_store.push_dispatch_enabled() \
                     is false. Call .with_push_dispatch_enabled(true) on the backend \
                     storage before passing it to .storage()."
                        .into(),
                ));
            }
            (false, true) => {
                return Err(A2aError::Internal(
                    "atomic_store.push_dispatch_enabled() is true but no \
                     push_delivery_store is wired. Pending-dispatch markers would be \
                     written with no consumer, imposing load-bearing infra for no \
                     benefit. If you need to populate markers for an external \
                     consumer, open an issue for a distinctly-named opt-in — for now, \
                     this configuration is rejected."
                        .into(),
                ));
            }
        }

        let push_dispatcher: Option<Arc<crate::push::PushDispatcher>> =
            if let Some(push_delivery) = push_delivery_store.as_ref() {
                let push_delivery_backend = push_delivery.backend_name();
                if task_backend != push_delivery_backend {
                    return Err(A2aError::Internal(format!(
                        "Storage backend mismatch: task={task_backend}, \
                         push_delivery={push_delivery_backend}. \
                         All storage traits must share one backend so atomic commits span them."
                    )));
                }

                // Claim expiry must exceed the worst-case
                // retry horizon so a claim held by a healthy worker is
                // never mis-classified as stale mid-retry. Upper bound
                // for the horizon is `max_attempts * backoff_cap`
                // (every attempt waits the cap), which is conservative
                // and independent of jitter.
                let retry_horizon = self
                    .runtime_config
                    .push_backoff_cap
                    .saturating_mul(self.runtime_config.push_max_attempts as u32);
                if self.runtime_config.push_claim_expiry <= retry_horizon {
                    return Err(A2aError::Internal(format!(
                        "push_claim_expiry ({:?}) must be greater than retry horizon \
                         (push_max_attempts={} * push_backoff_cap={:?} = {:?}). \
                         Raise push_claim_expiry or lower push_max_attempts/push_backoff_cap.",
                        self.runtime_config.push_claim_expiry,
                        self.runtime_config.push_max_attempts,
                        self.runtime_config.push_backoff_cap,
                        retry_horizon
                    )));
                }

                // Build the push-delivery worker + dispatcher now that
                // we've validated the horizon. Runtime config carries
                // the full worker tuning; the dispatcher closes the
                // commit-to-POST loop so every terminal status commit
                // fans out to registered push configs.
                let delivery_cfg = crate::push::delivery::PushDeliveryConfig::from_runtime_config(
                    &self.runtime_config,
                );

                let instance_id = format!("a2a-server-{}", uuid::Uuid::now_v7());
                let worker = crate::push::delivery::PushDeliveryWorker::new(
                    push_delivery.clone(),
                    delivery_cfg,
                    self.outbound_url_validator.clone(),
                    instance_id,
                    // Set together with the store.
                    self.push_transport.clone().ok_or_else(|| {
                        A2aError::Internal("push delivery has no transport".into())
                    })?,
                );

                Some(Arc::new(crate::push::PushDispatcher::new(
                    Arc::new(worker),
                    push_storage.clone(),
                    task_storage.clone(),
                    service.clone(),
                )))
            } else {
                None
            };

        // Collect and merge security contributions
        let contributions: Vec<SecurityContribution> = self
            .middleware
            .iter()
            .map(|m| m.security_contribution())
            .collect();
        let merged = merge_stacked_contributions(&contributions)?;

        // Validate scheme references in every
        // build-materializable advertised card surface. The merge
        // applied here mirrors `SecurityAugmentedExecutor::agent_card()`
        // so validation sees the exact surface clients will receive.
        let public_materialized = apply_security_merge(executor.agent_card(), &merged);
        validate_card_security_references(&public_materialized, "agent_card")?;
        if let Some(extended_raw) = executor.extended_agent_card(None) {
            let extended_materialized = apply_security_merge(extended_raw, &merged);
            validate_card_security_references(&extended_materialized, "extended_agent_card")?;
        }

        let mut http_config = self
            .http_config
            .unwrap_or_else(|| default_http_config(&self.runtime_config));
        // The handler holds protocol requests to `max_request_bytes`; the transport must
        // not refuse them first.
        http_config.limits.max_body_bytes = http_config
            .limits
            .max_body_bytes
            .max(self.max_request_bytes);

        let state = AppState {
            executor,
            task_storage,
            push_storage,
            event_store,
            atomic_store,
            event_broker: TaskEventBroker::new(),
            middleware_stack: Arc::new(MiddlewareStack::new(self.middleware)),
            runtime_config: self.runtime_config,
            in_flight: Arc::new(crate::server::in_flight::InFlightRegistry::new()),
            cancellation_supervisor,
            push_delivery_store,
            push_dispatcher,
            service,
            // A long-lived binary server never enqueues: a spawned task is
            // durable in its process.
            durable_executor_queue: None,
        };
        crate::server::liveness::spawn_loops(&state);
        spawn_server_loops(&state);

        Ok(A2aServer {
            state,
            scope: Arc::new(scope),
            merged_security: merged,
            bind_addr: self.bind_addr,
            routes: self.routes,
            max_request_bytes: self.max_request_bytes,
            http_config,
            shutdown_grace: self.shutdown_grace,
        })
    }
}

impl Default for A2aServerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Start the cross-instance cancel poller, the push reclaim sweep and retention maintenance on
/// the server's scope. Every way of serving a built server gets them.
fn spawn_server_loops(state: &AppState) {
    let config = &state.runtime_config;
    let service = state.service.clone();

    service.spawn(crate::server::in_flight::run_cross_instance_cancel_poller(
        Arc::clone(&state.in_flight),
        Arc::clone(&state.cancellation_supervisor),
        service.clone(),
        config.cross_instance_cancel_poll_interval,
        config.cancel_abort_grace,
        turul_rt_core::CancellationToken::new(),
    ));

    // Push-delivery reclaim loop. Two
    // enumerations run per tick:
    //
    // 1. `list_stale_pending_dispatches` — events whose initial
    //    fan-out died (e.g. persistent config-store outage)
    //    before any claim rows were created. The dispatcher
    //    reloads the task and re-runs the fan-out; each
    //    per-config delivery then creates or refreshes its
    //    claim row.
    //
    // 2. `list_reclaimable_claims` — claim rows that reached a
    //    non-terminal expired state (worker exhausted its
    //    bounded persist retry). The dispatcher re-invokes
    //    `deliver()` which re-claims and re-POSTs.
    //
    // Staleness threshold for pending dispatches: claim_expiry,
    // the same budget the builder already validates must exceed
    // the retry horizon. In-progress dispatches stay under this
    // threshold; only genuinely stuck markers get picked up.
    if let (Some(store), Some(dispatcher)) = (
        state.push_delivery_store.clone(),
        state.push_dispatcher.clone(),
    ) {
        let interval = config.push_reclaim_sweep_interval;
        let batch = config.push_reclaim_sweep_batch;
        let pending_stale_threshold = config.push_claim_expiry;
        let timer = service.clone();
        service.spawn(async move {
            let mut next = timer.now();
            loop {
                timer.sleep_until(next).await;
                next = timer.after(interval);
                let cutoff = std::time::SystemTime::now()
                    .checked_sub(pending_stale_threshold)
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                match store.list_stale_pending_dispatches(cutoff, batch).await {
                    Ok(rows) if !rows.is_empty() => {
                        tracing::warn!(
                            target: "turul_a2a::push_pending_dispatches_stale",
                            count = rows.len(),
                            "reclaim sweep found stale pending-dispatch \
                             markers; re-running fan-out"
                        );
                        for row in rows {
                            dispatcher.redispatch_pending(row).await;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(
                            target: "turul_a2a::push_pending_sweep_error",
                            error = %e,
                            "pending-dispatch sweep failed"
                        );
                    }
                }
                match store.list_reclaimable_claims(batch).await {
                    Ok(rows) if !rows.is_empty() => {
                        tracing::warn!(
                            target: "turul_a2a::push_claims_reclaimed",
                            count = rows.len(),
                            "reclaim sweep found expired non-terminal \
                             push claims; redispatching"
                        );
                        for row in rows {
                            dispatcher.redispatch_one(row).await;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(
                            target: "turul_a2a::push_sweep_error",
                            error = %e,
                            "push claim sweep failed"
                        );
                    }
                }
            }
        });
    }

    // Opt-in retention-maintenance loop. Reaps expired events and
    // tasks on a fixed cadence. Off unless `.maintenance(..)` was
    // called on the builder. Each tick calls `cleanup_expired` and
    // logs the deleted count; storage errors are logged and the loop
    // continues so a transient backend failure does not kill it.
    if let Some(interval) = config.maintenance_interval {
        let event_store = state.event_store.clone();
        let timer = service.clone();
        service.spawn(async move {
            // The first cleanup runs one full interval after startup.
            let mut next = timer.after(interval);
            loop {
                timer.sleep_until(next).await;
                next = timer.after(interval);
                match event_store.cleanup_expired().await {
                    Ok(deleted) => {
                        tracing::info!(
                            target: "turul_a2a::maintenance_cleanup",
                            deleted,
                            "retention maintenance reaped expired rows"
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            target: "turul_a2a::maintenance_cleanup_error",
                            error = %e,
                            "retention maintenance cleanup failed; \
                             will retry next tick"
                        );
                    }
                }
            }
        });
    }
}

/// Merge stacked contributions (AND semantics).
///
/// Schemes: union with collision detection (identical = dedup, different = error).
/// Requirements: Cartesian product (AND).
fn merge_stacked_contributions(
    contributions: &[SecurityContribution],
) -> Result<SecurityContribution, A2aError> {
    let mut merged = SecurityContribution::new();

    if contributions.is_empty() {
        return Ok(merged);
    }

    // 1. Collect schemes with collision detection
    let mut seen_schemes: std::collections::HashMap<String, turul_a2a_proto::SecurityScheme> =
        std::collections::HashMap::new();

    for contrib in contributions {
        for (name, scheme) in &contrib.schemes {
            if let Some(existing) = seen_schemes.get(name) {
                // Check semantic equality
                if !schemes_equivalent(existing, scheme) {
                    return Err(A2aError::Internal(format!(
                        "Security scheme collision: '{}' has conflicting definitions",
                        name
                    )));
                }
                // Identical — skip (dedup)
            } else {
                seen_schemes.insert(name.clone(), scheme.clone());
                merged.schemes.push((name.clone(), scheme.clone()));
            }
        }
    }

    // 2. Compute requirements via Cartesian product (AND)
    let requirement_sets: Vec<&[turul_a2a_proto::SecurityRequirement]> = contributions
        .iter()
        .filter(|c| !c.requirements.is_empty())
        .map(|c| c.requirements.as_slice())
        .collect();

    if requirement_sets.is_empty() {
        return Ok(merged);
    }

    let mut combined: Vec<turul_a2a_proto::SecurityRequirement> = requirement_sets[0].to_vec();

    for alternatives in &requirement_sets[1..] {
        let mut new_combined = Vec::new();
        for existing in &combined {
            for alt in *alternatives {
                let mut merged_schemes = existing.schemes.clone();
                for (name, scopes) in &alt.schemes {
                    merged_schemes
                        .entry(name.clone())
                        .and_modify(|existing_scopes| {
                            // Union scopes, dedup + sort
                            for s in &scopes.list {
                                if !existing_scopes.list.contains(s) {
                                    existing_scopes.list.push(s.clone());
                                }
                            }
                            existing_scopes.list.sort();
                            existing_scopes.list.dedup();
                        })
                        .or_insert_with(|| scopes.clone());
                }
                new_combined.push(turul_a2a_proto::SecurityRequirement {
                    schemes: merged_schemes,
                });
            }
        }
        combined = new_combined;
    }

    merged.requirements = combined;
    Ok(merged)
}

/// Apply a `SecurityContribution` to a raw `AgentCard`, producing the
/// card that clients actually see. Mirrors the per-request merge in
/// `SecurityAugmentedExecutor::agent_card()` so build-time validation
/// and runtime serving agree on the final surface.
fn apply_security_merge(
    mut card: turul_a2a_proto::AgentCard,
    security: &SecurityContribution,
) -> turul_a2a_proto::AgentCard {
    for (name, scheme) in &security.schemes {
        card.security_schemes
            .entry(name.clone())
            .or_insert_with(|| scheme.clone());
    }
    for req in &security.requirements {
        card.security_requirements.push(req.clone());
    }
    card
}

/// Checks that every scheme name referenced by a `SecurityRequirement`
/// on the card appears in `card.security_schemes`. Runs post-merge
/// against the final advertised card (public or extended).
///
/// `surface` is the human-readable surface label (`agent_card` or
/// `extended_agent_card`) — included verbatim in the error so the
/// adopter can tell which card failed.
fn validate_card_security_references(
    card: &turul_a2a_proto::AgentCard,
    surface: &str,
) -> Result<(), A2aError> {
    for req in &card.security_requirements {
        for scheme_name in req.schemes.keys() {
            if !card.security_schemes.contains_key(scheme_name) {
                return Err(A2aError::InvalidRequest {
                    message: format!(
                        "{surface}: agent-level security requirement references \
                         undeclared scheme '{scheme_name}'"
                    ),
                });
            }
        }
    }
    for skill in &card.skills {
        for req in &skill.security_requirements {
            for scheme_name in req.schemes.keys() {
                if !card.security_schemes.contains_key(scheme_name) {
                    return Err(A2aError::InvalidRequest {
                        message: format!(
                            "{surface}: skill '{skill_id}' references \
                             undeclared security scheme '{scheme_name}'",
                            skill_id = skill.id
                        ),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Semantic equality for SecurityScheme.
///
/// Uses structural PartialEq on proto types. This is correct for:
/// - ApiKeySecurityScheme (no maps)
/// - HttpAuthSecurityScheme (no maps)
/// - MutualTlsSecurityScheme (no maps)
///
/// Limitation: For OAuth2SecurityScheme and OpenIdConnectSecurityScheme,
/// scope maps (HashMap) have non-deterministic iteration order. PartialEq
/// on HashMap compares by content (not order), so this is correct for
/// HashMap but would need explicit normalization if proto ever uses
/// BTreeMap or sorted structures. Sufficient for the scheme types
/// this workspace supports (API Key + HTTP Bearer); revisit if new
/// scheme types introduce ordering-sensitive fields.
fn schemes_equivalent(
    a: &turul_a2a_proto::SecurityScheme,
    b: &turul_a2a_proto::SecurityScheme,
) -> bool {
    a == b
}

/// A configured A2A server ready to run.
pub struct A2aServer {
    state: AppState,
    /// Everything the server runs in the background. Shared with whatever serves the server,
    /// so the work lasts as long as either does.
    scope: Arc<TaskScope>,
    routes: Vec<(String, Arc<dyn Handler>)>,
    max_request_bytes: usize,
    http_config: turul_http::hyper::Config,
    shutdown_grace: Duration,
    merged_security: SecurityContribution,
    bind_addr: SocketAddr,
}

impl A2aServer {
    /// Returns a builder for configuring a server.
    pub fn builder() -> A2aServerBuilder {
        A2aServerBuilder::new()
    }

    /// The server's HTTP surface, to mount on any host or to call in a test. The card it
    /// serves includes what the middleware contributes to security.
    pub fn handler(&self) -> A2aHandler {
        A2aHandler::assemble(
            self.augmented_state().0,
            self.routes.clone(),
            self.max_request_bytes,
            Some(Arc::clone(&self.scope)),
        )
    }

    /// The tonic gRPC router with the Tower auth stack already layered. It shares storage, the
    /// event broker and the in-flight executor registry with [`Self::handler`], so a turn
    /// started on one transport is visible to the other.
    ///
    /// The returned router always applies the same [`MiddlewareStack`] as the HTTP path. A raw
    /// unauthenticated service accessor is deliberately not exposed — returning the inner
    /// service would permit adopters to compose it into a custom tonic server without the auth
    /// layer and silently bypass authentication.
    #[cfg(feature = "grpc")]
    pub fn grpc_router(&self) -> Result<crate::grpc::LayeredGrpcRouter, A2aError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(A2aError::Internal(
                "gRPC needs a runtime on the Tokio backend".into(),
            ));
        }
        let (state, _) = self.augmented_state();
        let middleware_stack = state.middleware_stack.clone();
        Ok(crate::grpc::make_owning_grpc_router(
            state,
            middleware_stack,
            Arc::clone(&self.scope),
        ))
    }

    /// Serve HTTP on `acceptor`, which is any listener or a TLS listener. Serving stops when
    /// the returned value is dropped.
    ///
    /// # Errors
    ///
    /// Returns `A2aError::Internal` when the HTTP server cannot start.
    pub fn serve(self, acceptor: impl Acceptor) -> Result<RunningA2aServer, A2aError> {
        let state = self.state.clone();
        let scope = Arc::clone(&self.scope);
        let shutdown_grace = self.shutdown_grace;
        let server = turul_http::hyper::Server::builder()
            .listener(acceptor)
            .handler(self.handler())
            .config(self.http_config)
            .build()
            .map_err(|e| A2aError::Internal(format!("Failed to start serving: {e}")))?;
        Ok(RunningA2aServer {
            server,
            state,
            scope,
            shutdown_grace,
        })
    }

    /// Stop a server whose [`handler`](Self::handler) an application hosts. New messages are
    /// refused and open streams end at once. Sends and executors then have `grace` to
    /// finish; what remains is cancelled, then aborted, and its task is failed. The
    /// background work stops last. A tonic server built on [`Self::grpc_router`] is the
    /// application's to stop, after this returns.
    pub async fn shutdown(self, grace: Duration) {
        self.state.service.close();
        crate::server::shutdown::drain(&self.state, grace).await;
        self.scope.cancel();
    }

    /// A copy of the state with the middleware's security contributions on the agent card,
    /// and whether there were any.
    pub(crate) fn augmented_state(&self) -> (AppState, bool) {
        let mut state = self.state.clone();
        if self.merged_security.is_empty() {
            return (state, false);
        }
        state.executor = Arc::new(SecurityAugmentedExecutor {
            inner: state.executor,
            security: self.merged_security.clone(),
        });
        (state, true)
    }

    /// Bind the configured address without serving yet.
    ///
    /// The returned [`BoundA2aServer`] holds the listening socket, so
    /// [`BoundA2aServer::local_addr`] reports the address actually bound —
    /// including the OS-assigned port when the builder was given port 0 —
    /// before any request is served. Connections that arrive between
    /// `bind` and [`BoundA2aServer::run`] wait in the listen backlog.
    ///
    /// # Errors
    ///
    /// Returns `A2aError::Internal` when the address cannot be bound.
    pub async fn bind(self) -> Result<BoundA2aServer, A2aError> {
        let bind_error = |e: std::io::Error| A2aError::Internal(format!("Failed to bind: {e}"));
        let listener = turul_rt::net::Net::current()
            .map_err(bind_error)?
            .bind(self.bind_addr)
            .await
            .map_err(bind_error)?;
        let local_addr = listener.local_addr().map_err(bind_error)?;
        tracing::info!("A2A server listening on {}", local_addr);
        Ok(BoundA2aServer {
            server: self,
            listener,
            local_addr,
        })
    }

    /// Bind the configured address and serve until the server exits.
    ///
    /// # Errors
    ///
    /// Returns `A2aError::Internal` when the address cannot be bound or serving
    /// fails.
    pub async fn run(self) -> Result<(), A2aError> {
        self.bind().await?.run().await
    }
}

/// An [`A2aServer`] that holds its listening socket but is not serving
/// yet, returned by [`A2aServer::bind`].
pub struct BoundA2aServer {
    server: A2aServer,
    listener: turul_rt::net::TcpListener,
    local_addr: SocketAddr,
}

impl BoundA2aServer {
    /// The address the listening socket is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Serve on the bound socket until the server exits.
    ///
    /// # Errors
    ///
    /// Returns `A2aError::Internal` when serving fails.
    pub async fn run(self) -> Result<(), A2aError> {
        let error = self.server.serve(self.listener)?.failed().await;
        Err(A2aError::Internal(format!("Server error: {error}")))
    }
}

/// A server that is serving. Dropping it stops it at once.
pub struct RunningA2aServer {
    server: turul_http::hyper::Server,
    state: AppState,
    scope: Arc<TaskScope>,
    shutdown_grace: Duration,
}

impl RunningA2aServer {
    /// Stop without leaving tasks behind: as [`A2aServer::shutdown`] with the builder's
    /// `shutdown_grace`, and the listener closes while that runs. Dropping the server
    /// instead aborts its executors and commits nothing.
    pub async fn shutdown(self) {
        self.state.service.close();
        // Long enough for the aborts, the commits and the answers that carry them.
        let answers = self
            .shutdown_grace
            .saturating_add(crate::server::shutdown::overtime(&self.state));
        let http = self.state.service.spawn(self.server.shutdown(answers));
        crate::server::shutdown::drain(&self.state, self.shutdown_grace).await;
        if let Err(error) = http.await {
            tracing::error!(%error, "the HTTP server did not shut down cleanly");
        }
        self.scope.cancel();
    }

    /// The address being served.
    pub fn local_addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    /// Resolves with the error that stopped the server from accepting, which only a fatal
    /// accept error does.
    pub async fn failed(&mut self) -> std::io::Error {
        self.server.failed().await
    }
}

/// A custom route may not shadow the protocol, and each path has one handler.
fn check_routes(routes: &[(String, Arc<dyn Handler>)]) -> Result<(), A2aError> {
    let mut seen = std::collections::HashSet::new();
    for (path, _) in routes {
        let refuse = |why: &str| Err(A2aError::Internal(format!("custom route `{path}` {why}")));
        if !path.starts_with('/') {
            return refuse("must begin with `/`");
        }
        if !seen.insert(path) {
            return refuse("is registered twice");
        }
        let owned = [::http::Method::GET, ::http::Method::POST]
            .iter()
            .any(|method| {
                crate::http::routes::find(method, path) != crate::http::routes::Route::NotFound
            });
        if owned {
            return refuse("is a path of the protocol");
        }
    }
    Ok(())
}

/// Wraps an executor to augment its agent card with merged security contributions.
struct SecurityAugmentedExecutor {
    inner: Arc<dyn AgentExecutor>,
    security: SecurityContribution,
}

#[async_trait::async_trait]
impl AgentExecutor for SecurityAugmentedExecutor {
    async fn execute(
        &self,
        task: &mut turul_a2a_types::Task,
        msg: &turul_a2a_types::Message,
        ctx: &crate::executor::ExecutionContext,
    ) -> Result<(), A2aError> {
        self.inner.execute(task, msg, ctx).await
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        apply_security_merge(self.inner.agent_card(), &self.security)
    }

    fn extended_agent_card(
        &self,
        claims: Option<&serde_json::Value>,
    ) -> Option<turul_a2a_proto::AgentCard> {
        self.inner
            .extended_agent_card(claims)
            .map(|card| apply_security_merge(card, &self.security))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::A2aError;
    use crate::executor::AgentExecutor;
    use turul_a2a_types::{Message, Task};

    struct DummyExecutor;

    #[async_trait::async_trait]
    impl AgentExecutor for DummyExecutor {
        async fn execute(
            &self,
            _task: &mut Task,
            _msg: &Message,
            _ctx: &crate::executor::ExecutionContext,
        ) -> Result<(), A2aError> {
            Ok(())
        }
        fn agent_card(&self) -> turul_a2a_proto::AgentCard {
            turul_a2a_proto::AgentCard::default()
        }
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn builder_requires_executor() {
        let result = A2aServer::builder().build();
        assert!(result.is_err());
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn builder_with_executor_defaults_storage() {
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .build()
            .unwrap();
        let _ = server.handler();
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn builder_with_explicit_storage() {
        // `.storage()` alone wires storage traits only. No push delivery
        // is implied — matches the common non-push-consumer deployment.
        let storage = InMemoryA2aStorage::new();
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(storage)
            .bind(([127, 0, 0, 1], 8080))
            .build()
            .unwrap();
        let _ = server.handler();
    }

    /// Fake event store with a different backend_name for mismatch testing.
    struct FakeEventStore;

    #[async_trait::async_trait]
    impl crate::storage::A2aEventStore for FakeEventStore {
        fn backend_name(&self) -> &'static str {
            "fake-backend"
        }
        async fn append_event(
            &self,
            _t: &str,
            _tid: &str,
            _e: crate::streaming::StreamEvent,
        ) -> Result<u64, crate::storage::A2aStorageError> {
            Ok(0)
        }
        async fn get_events_after(
            &self,
            _t: &str,
            _tid: &str,
            _s: u64,
        ) -> Result<Vec<(u64, crate::streaming::StreamEvent)>, crate::storage::A2aStorageError>
        {
            Ok(vec![])
        }
        async fn latest_sequence(
            &self,
            _t: &str,
            _tid: &str,
        ) -> Result<u64, crate::storage::A2aStorageError> {
            Ok(0)
        }
        async fn cleanup_expired(&self) -> Result<u64, crate::storage::A2aStorageError> {
            Ok(0)
        }
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn mixed_backend_rejected_at_build() {
        // Task + push = in-memory, event = fake-backend → should fail
        let result = A2aServer::builder()
            .executor(DummyExecutor)
            .event_store(FakeEventStore)
            .build();

        match result {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("backend mismatch") || msg.contains("Storage backend mismatch"),
                    "Error should mention backend mismatch: {msg}"
                );
            }
            Ok(_) => panic!("Mixed backends should be rejected"),
        }
    }

    /// Fake atomic store with a different backend_name for mismatch testing.
    struct FakeAtomicStore;

    #[async_trait::async_trait]
    impl crate::storage::A2aAtomicStore for FakeAtomicStore {
        fn backend_name(&self) -> &'static str {
            "fake-atomic"
        }
        async fn create_task_with_events(
            &self,
            _t: &str,
            _o: &str,
            task: turul_a2a_types::Task,
            _e: Vec<crate::streaming::StreamEvent>,
        ) -> Result<(turul_a2a_types::Task, Vec<u64>), crate::storage::A2aStorageError> {
            Ok((task, vec![]))
        }
        async fn update_task_status_with_events(
            &self,
            _t: &str,
            _tid: &str,
            _o: &str,
            _s: turul_a2a_types::TaskStatus,
            _e: Vec<crate::streaming::StreamEvent>,
        ) -> Result<(turul_a2a_types::Task, Vec<u64>), crate::storage::A2aStorageError> {
            unimplemented!()
        }
        async fn update_task_with_events(
            &self,
            _t: &str,
            _o: &str,
            _task: turul_a2a_types::Task,
            _e: Vec<crate::streaming::StreamEvent>,
        ) -> Result<Vec<u64>, crate::storage::A2aStorageError> {
            Ok(vec![])
        }
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn mixed_atomic_backend_rejected_at_build() {
        // Task + push + event = in-memory, atomic = fake-atomic → should fail
        let result = A2aServer::builder()
            .executor(DummyExecutor)
            .atomic_store(FakeAtomicStore)
            .build();

        match result {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("backend mismatch") || msg.contains("Storage backend mismatch"),
                    "Error should mention backend mismatch: {msg}"
                );
            }
            Ok(_) => panic!("Mixed atomic backend should be rejected"),
        }
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn same_backend_accepted() {
        // All four from the same InMemoryA2aStorage — should succeed
        let storage = InMemoryA2aStorage::new();
        let result = A2aServer::builder()
            .executor(DummyExecutor)
            .task_storage(storage.clone())
            .push_storage(storage.clone())
            .event_store(storage.clone())
            .atomic_store(storage)
            .build();

        assert!(result.is_ok(), "Same backend should be accepted");
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn unified_storage_accepted() {
        // Single .storage() call — the preferred path. No push-delivery
        // wiring implied.
        let result = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(InMemoryA2aStorage::new())
            .build();

        assert!(result.is_ok(), "Unified .storage() should be accepted");
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn runtime_config_setters_survive_build() {
        // Invariant: builder setters for runtime-config knobs must propagate
        // into the built server's AppState so that handlers can read
        // them via `state.runtime_config`. This test exists to prevent the
        // regression where setters silently become no-ops.
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            // One representative setter per consumer group.
            .blocking_task_timeout(Duration::from_secs(42))
            .timeout_abort_grace(Duration::from_secs(7))
            .cancel_handler_grace(Duration::from_secs(3))
            .cancel_handler_poll_interval(Duration::from_millis(50))
            .cross_instance_cancel_poll_interval(Duration::from_secs(2))
            .push_max_attempts(17)
            .push_backoff_base(Duration::from_millis(500))
            .push_backoff_cap(Duration::from_secs(90))
            .push_backoff_jitter(0.5)
            .push_request_timeout(Duration::from_secs(20))
            .push_connect_timeout(Duration::from_secs(3))
            .push_read_timeout(Duration::from_secs(15))
            .push_claim_expiry(Duration::from_secs(20 * 60))
            .push_config_cache_ttl(Duration::from_secs(10))
            .push_failed_delivery_retention(Duration::from_secs(48 * 60 * 60))
            .push_max_payload_bytes(2 * 1024 * 1024)
            .allow_insecure_push_urls(true)
            .build()
            .expect("build must succeed");

        let cfg = &server.state.runtime_config;
        assert_eq!(cfg.blocking_task_timeout, Duration::from_secs(42));
        assert_eq!(cfg.timeout_abort_grace, Duration::from_secs(7));
        assert_eq!(cfg.cancel_handler_grace, Duration::from_secs(3));
        assert_eq!(cfg.cancel_handler_poll_interval, Duration::from_millis(50));
        assert_eq!(
            cfg.cross_instance_cancel_poll_interval,
            Duration::from_secs(2)
        );
        assert_eq!(cfg.push_max_attempts, 17);
        assert_eq!(cfg.push_backoff_base, Duration::from_millis(500));
        assert_eq!(cfg.push_backoff_cap, Duration::from_secs(90));
        assert!((cfg.push_backoff_jitter - 0.5).abs() < f32::EPSILON);
        assert_eq!(cfg.push_request_timeout, Duration::from_secs(20));
        assert_eq!(cfg.push_connect_timeout, Duration::from_secs(3));
        assert_eq!(cfg.push_read_timeout, Duration::from_secs(15));
        assert_eq!(cfg.push_claim_expiry, Duration::from_secs(20 * 60));
        assert_eq!(cfg.push_config_cache_ttl, Duration::from_secs(10));
        assert_eq!(
            cfg.push_failed_delivery_retention,
            Duration::from_secs(48 * 60 * 60)
        );
        assert_eq!(cfg.push_max_payload_bytes, 2 * 1024 * 1024);
        assert!(cfg.allow_insecure_push_urls);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn runtime_config_defaults_reach_built_server() {
        // Second half of the contract: when no setters are called, the
        // documented defaults land in AppState.
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .build()
            .expect("build must succeed");

        let cfg = &server.state.runtime_config;
        let defaults = RuntimeConfig::default();
        assert_eq!(cfg.blocking_task_timeout, defaults.blocking_task_timeout);
        assert_eq!(cfg.push_max_attempts, defaults.push_max_attempts);
        assert_eq!(
            cfg.allow_insecure_push_urls,
            defaults.allow_insecure_push_urls
        );
    }

    // -----------------------------------------------------------------
    // Push delivery store wiring
    // -----------------------------------------------------------------

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn unified_storage_does_not_auto_wire_push_delivery_store() {
        // `.storage()` wires storage traits only.
        // Implementing the push-delivery trait is not intent to deliver —
        // a non-push deployment must be able to pass any all-in-one
        // backend without opting in to push semantics.
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(InMemoryA2aStorage::new())
            .build()
            .expect("build must succeed");
        assert!(
            server.state.push_delivery_store.is_none(),
            ".storage() must NOT auto-wire push_delivery_store — push is opt-in via .push_delivery_store()"
        );
        assert!(
            server.state.push_dispatcher.is_none(),
            "no delivery store, no dispatcher"
        );
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn default_storage_leaves_push_delivery_store_unset() {
        // When no storage is passed at all, push delivery is opt-in —
        // push-config CRUD must still work but no worker gets spawned.
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .build()
            .expect("build must succeed");
        assert!(
            server.state.push_delivery_store.is_none(),
            "default build must leave push_delivery_store unset"
        );
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn explicit_push_delivery_store_setter() {
        // The individual setter exists for mixed-backend tests. It should
        // also satisfy the same-backend check when paired with matching
        // storage.
        let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(storage.clone())
            .push_delivery_store(storage, crate::push::test_transport())
            .build()
            .expect("build must succeed");
        assert!(server.state.push_delivery_store.is_some());
        assert!(
            server.state.push_dispatcher.is_some(),
            "a wired delivery store gets a dispatcher, so terminal commits fan out"
        );
    }

    // -----------------------------------------------------------------
    // Push-dispatch consistency: the atomic store's pending-dispatch
    // marker must be writable iff a push delivery consumer is wired,
    // and the builder rejects inconsistent configurations on both axes.
    // -----------------------------------------------------------------

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn builder_rejects_push_consumer_without_dispatch_enabled() {
        // `push_delivery_store` wired + atomic store's
        // `push_dispatch_enabled=false` ⇒ consumer would never receive
        // durable markers. Build must fail and cite `with_push_dispatch_enabled`.
        let storage = InMemoryA2aStorage::new(); // flag defaults to false
        let res = A2aServer::builder()
            .executor(DummyExecutor)
            .task_storage(storage.clone())
            .push_storage(storage.clone())
            .event_store(storage.clone())
            .atomic_store(storage.clone())
            .cancellation_supervisor(storage.clone())
            .push_delivery_store(storage, crate::push::test_transport())
            .build();
        let err = match res {
            Err(e) => e.to_string(),
            Ok(_) => panic!("orphan delivery store must be rejected"),
        };
        assert!(
            err.contains("push_delivery_store wired")
                && err.contains("push_dispatch_enabled")
                && err.contains("with_push_dispatch_enabled(true)"),
            "error should name the fix: {err}"
        );
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn builder_rejects_push_dispatch_without_consumer() {
        // `push_dispatch_enabled=true` + no `push_delivery_store` ⇒
        // markers would accumulate with no reader. Build must fail and
        // mention the no-consumer rationale.
        let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
        let res = A2aServer::builder()
            .executor(DummyExecutor)
            .task_storage(storage.clone())
            .push_storage(storage.clone())
            .event_store(storage.clone())
            .atomic_store(storage.clone())
            .cancellation_supervisor(storage)
            // deliberately no .push_delivery_store(...)
            .build();
        let err = match res {
            Err(e) => e.to_string(),
            Ok(_) => panic!("orphan dispatch flag must be rejected"),
        };
        assert!(
            err.contains("push_dispatch_enabled() is true") && err.contains("no consumer"),
            "error should cite the orphaned-marker rationale: {err}"
        );
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn builder_accepts_push_fully_wired() {
        // Positive case: storage opted in via `with_push_dispatch_enabled(true)`
        // AND delivery store explicitly wired via `.push_delivery_store(...)`.
        let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
        let res = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(storage.clone())
            .push_delivery_store(storage, crate::push::test_transport())
            .build();
        assert!(res.is_ok(), "push fully wired must build: {:?}", res.err());
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn builder_accepts_non_push_deployment() {
        // Positive case: both flag off and no delivery store.
        let storage = InMemoryA2aStorage::new(); // flag defaults to false
        let res = A2aServer::builder()
            .executor(DummyExecutor)
            .task_storage(storage.clone())
            .push_storage(storage.clone())
            .event_store(storage.clone())
            .atomic_store(storage.clone())
            .cancellation_supervisor(storage)
            .build();
        assert!(
            res.is_ok(),
            "non-push deployment must build: {:?}",
            res.err()
        );
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn retry_horizon_violation_rejected() {
        // push_claim_expiry <= max_attempts * backoff_cap must fail fast
        //. The in-memory delivery store is required to
        // trigger the check — so push must be explicitly wired.
        let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
        let res = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(storage.clone())
            .push_delivery_store(storage, crate::push::test_transport())
            .push_max_attempts(10)
            .push_backoff_cap(Duration::from_secs(60))
            // 10 * 60s = 600s — equal to claim expiry, which is <=, so rejected.
            .push_claim_expiry(Duration::from_secs(600))
            .build();
        let err = match res {
            Err(e) => e,
            Ok(_) => panic!("retry horizon violation must be rejected"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("retry horizon") || msg.contains("push_claim_expiry"),
            "error should mention retry horizon: {msg}"
        );
    }

    // Test middleware that contributes a non-empty SecurityContribution
    // so `into_augmented_state` must rebuild the state. Accepts every
    // request — this test is about wiring, not auth behaviour.
    struct ContribMiddleware;

    #[async_trait::async_trait]
    impl A2aMiddleware for ContribMiddleware {
        async fn before_request(
            &self,
            _ctx: &mut crate::middleware::RequestContext,
        ) -> Result<(), crate::middleware::MiddlewareError> {
            Ok(())
        }
        fn security_contribution(&self) -> SecurityContribution {
            SecurityContribution::new().with_scheme(
                "TestApiKey",
                turul_a2a_proto::SecurityScheme {
                    scheme: Some(
                        turul_a2a_proto::security_scheme::Scheme::ApiKeySecurityScheme(
                            turul_a2a_proto::ApiKeySecurityScheme {
                                description: "test".into(),
                                location: "header".into(),
                                name: "X-Test-Key".into(),
                            },
                        ),
                    ),
                },
                vec![],
            )
        }
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn the_http_limits_follow_the_server_settings() {
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .blocking_task_timeout(Duration::from_secs(120))
            .timeout_abort_grace(Duration::from_secs(3))
            .max_request_bytes(16 * 1024 * 1024)
            .build()
            .unwrap();
        let config = server.http_config;
        assert_eq!(config.request_timeout, Some(Duration::from_secs(133)));
        assert_eq!(config.limits.max_body_bytes, 16 * 1024 * 1024);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn push_delivery_store_survives_security_augmentation() {
        // Regression: the rebuilt AppState used to hard-code
        // push_delivery_store: None, silently disabling push delivery on
        // every auth-gated deployment. The augmented state must carry the
        // same claim-store Arc the builder installed.
        let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(storage.clone())
            .push_delivery_store(storage, crate::push::test_transport())
            .middleware(Arc::new(ContribMiddleware))
            .build()
            .expect("build must succeed");
        // Sanity: push_delivery_store is wired pre-augmentation.
        assert!(server.state.push_delivery_store.is_some());

        let (augmented, had_security) = server.augmented_state();
        assert!(
            had_security,
            "ContribMiddleware contributed a scheme — augmentation must run"
        );
        assert!(
            augmented.push_delivery_store.is_some(),
            "push_delivery_store must survive security augmentation"
        );
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn push_delivery_store_passthrough_without_security() {
        // With no contributing middleware, `into_augmented_state` returns
        // the original state unchanged — the store must still be present.
        let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(storage.clone())
            .push_delivery_store(storage, crate::push::test_transport())
            .build()
            .expect("build must succeed");
        let (state, had_security) = server.augmented_state();
        assert!(!had_security);
        assert!(state.push_delivery_store.is_some());
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn retry_horizon_satisfied_accepted() {
        // push_claim_expiry > max_attempts * backoff_cap succeeds.
        let storage = InMemoryA2aStorage::new().with_push_dispatch_enabled(true);
        let server = A2aServer::builder()
            .executor(DummyExecutor)
            .storage(storage.clone())
            .push_delivery_store(storage, crate::push::test_transport())
            .push_max_attempts(5)
            .push_backoff_cap(Duration::from_secs(60))
            .push_claim_expiry(Duration::from_secs(5 * 60 + 1))
            .build()
            .expect("horizon-satisfying config must build");
        assert!(server.state.push_delivery_store.is_some());
    }
}
