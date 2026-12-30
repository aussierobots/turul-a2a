# Changelog

All notable changes to the `turul-a2a` workspace are documented here.
This project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Format inspired by [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.3.0] — 2026-12-29

### Added

- `A2aServer::handler()` gives the server as a `turul_http::Handler`, so an application can wrap it; `A2aServer::serve(listener)` serves it on a listener you bind; `A2aServerBuilder::route(path, handler)` adds your own routes (no authentication or `A2A-Version` check, and protocol paths are refused); `max_request_bytes` and `http_config` set the body and connection limits.
- Workload classification: the server runs reads, cancels and subscriptions in the runtime's `Control` class and sends in `User`. `AgentExecutor::task_class` and `A2aServerBuilder::executor_class` move compute-heavy executors to `Cpu`. It separates work only on a runtime with workers for those classes.
- Graceful shutdown: `RunningA2aServer::shutdown` (or `A2aServer::shutdown(grace)` when you host the handler) refuses new messages with HTTP 503 / JSON-RPC -32603 / gRPC UNAVAILABLE (`A2aError::ShuttingDown`), ends open streams, lets executors finish for `shutdown_grace` (30 s), then cancels and aborts the rest and fails their tasks. Tasks waiting on the client are left alone.
- `turul-a2a-auth` features `aws_lc_rs` (default) and `rust_crypto` select the JWT crypto backend. For RustCrypto, set `default-features = false, features = ["rust_crypto"]` on both `turul-a2a-auth` and your own `turul-jwt-validator` dependency.

### Changed

- **Breaking, server:** Axum is no longer used or exposed. `into_router`, `into_routers` and `into_tonic_router` are replaced by `handler()` and `grpc_router()`. `router::build_router`, `jsonrpc::jsonrpc_dispatch_handler`, `middleware::AuthLayer` and `middleware::TransportComplianceLayer` are removed, and the `router::core_*` functions return `Result<serde_json::Value, A2aError>`. Lambda's `lambda_to_axum_request`, `axum_to_lambda_response` and `NoStreamingLayer` become `lambda_to_request` and `response_to_lambda`.
- **Behaviour, server:** requests time out after the blocking-send time plus its abort grace plus 10 seconds (45 with the defaults; streams are not cut once their head is sent), and a client that does not read a stream event within 10 seconds is disconnected. A malformed query string is answered with `Invalid query string: …`. A client that disconnects no longer ends the send it started. On Lambda the invocation deadline shortens the blocking-send wait, so the reply arrives before the invocation is stopped.
- **Behaviour, server:** the HTTP server now limits what `axum::serve` did not: 1024 connections at once (streams included), 30 s each to read request headers, to write, and to finish an unread body, and request bodies of 8 MiB (raised to `max_request_bytes` when that is larger). `http_config` changes these.
- **Breaking, executors:** `ExecutionContext::cancellation` is `turul_rt_core::CancellationToken` in place of `tokio_util`'s. `is_cancelled` and `cancelled` work as before.
- **Breaking, custom hosting:** `TaskEventBroker`'s `subscribe`, `notify` and `has_channel` are no longer `async`, `remove` is gone (a task's entry goes with its last subscriber), and `subscribe` returns `TaskEvents` (`changed().await`) in place of a Tokio broadcast receiver.
- **Breaking, server:** `A2aServerBuilder::build` and the Lambda builder's `build` must be called on a `turul-rt` runtime (`#[turul_rt::main(backend = "tokio")]` for a self-hosted server). The server's executors and background work run on the runtime current at `build`, which must be the one that serves it, and the background work now starts at `build`, so it runs however the server is served. A zero push reclaim sweep or maintenance interval is rejected.
- **Breaking, serving:** `A2aServerBuilder::bind`, `A2aServer::bind`, `A2aServer::run` and `BoundA2aServer` are removed. Bind a listener yourself and pass it to `A2aServer::serve`.
- **Breaking, custom hosting:** `AppState` and `SpawnDeps` have a `service: Service` field, `PushDispatcher::new` takes a `Service` as its fourth argument, and `InFlightHandle::new` takes a `Service` in place of a spawned task; start the task with `InFlightHandle::spawn`. `set_spawned` and `take_spawned` are removed. `run_cross_instance_cancel_poller` takes a `Service` after the supervisor, and a `turul_rt_core::CancellationToken` to stop it.
- **Breaking, push:** `push_delivery_store(store, transport)` and `PushDeliveryWorker::new` take a `PushTransport`, built from your outbound connector and `rustls` client configuration (which certificates are trusted and which crypto provider is used is now yours to choose). `TokioDnsResolver` is now `SystemDnsResolver`. Delivery no longer uses `reqwest`; credentials written into a webhook URL are no longer sent (use the config's `authentication`), `push_read_timeout` now bounds, together with the connect timeout, the whole wait for the response status, and delivery no longer reads `HTTP_PROXY` / `HTTPS_PROXY`: put egress control in the connector you give it.
- **Breaking, Tokio-only parts:** on the native backend, SQLite, PostgreSQL and DynamoDB storage, `grpc_router()`, the gRPC client, the Lambda handler, the SQS queue and bearer authentication are refused with an error that names the Tokio backend. `A2aServer::grpc_router` and `DynamoDbA2aStorage::from_client` now return a `Result`, and `A2aMiddleware` has a defaulted `check_runtime` that `build()` calls. `turul-a2a` no longer turns on every `tokio` feature: if you relied on that, enable the features you use.
- **Breaking, client:** `turul-a2a-client` no longer uses `reqwest`. `A2aClient::new` and `A2aClient::discover` take the HTTP transport as a second argument, an `Arc<dyn HttpClient>` from `turul-http`, and run on a `turul-rt` runtime (native, Tokio or WebAssembly). The crate README shows the setup for HTTP, HTTPS and the browser. See ADR-034.
- **Breaking, client:** a call now times out after 60 seconds (a streaming call until its response head), and a reply or a single stream event may be at most 64 MiB. Change them with `with_timeout` and `with_max_response_bytes`. Redirects are not followed (except on WebAssembly, where `fetch` follows them), proxy environment variables are not read, credentials in the base URL are refused, and a stream event cut off by the end of the stream is dropped.
- **Client limitation:** no TCP keepalive is set, so a stream on a connection that dies silently waits until you stop it.
- **Breaking, client errors:** `A2aClientError::Request` holds a `turul_http::HttpError` (match `HttpError::Timeout` instead of calling `is_timeout()`). `Json` is now `Decode`, `Sse` is now `Stream`, and `StreamClosed` is removed.
- **Breaking, bearer auth:** `turul-a2a-auth` requires `turul-jwt-validator 0.4` (was 0.3). `BearerMiddleware::new` takes that crate's `JwtValidator`, so if you build one, move your own `turul-jwt-validator` requirement to `"0.4"` in the same update. `JwtValidator::with_algorithms` now takes `turul_jwt_validator::Algorithm` instead of the `jsonwebtoken` type.
- Bearer tokens with an unknown or malformed `crit` header, or with `b64: false`, are rejected. JWKS keys whose `alg` is unsupported or contradicts `kty`/`crv` are skipped.
- MSRV raised from 1.94 to 1.94.1, which current AWS SDK releases require. Builds on exactly Rust 1.94.0 must update.
- `turul-a2a-patterns`: `jsonschema 0.60 → 0.68`. Skill schema validation picks up upstream correctness fixes, so some malformed schemas that previously loaded are now rejected.

### Fixed

- On SQLite and PostgreSQL, a task whose events retention had deleted numbered its next event from 1 again. A stream that had already read past that number missed the new events, and their push delivery could be taken as already made.
- On PostgreSQL, a push config registered while a commit was in progress could be stamped as older than that commit and be delivered its events.
- Retention left the push configs of deleted tasks behind on the in-memory, SQLite and PostgreSQL stores. They are now removed once no delivery of the task is outstanding.
- With push delivery enabled, the in-memory store could deadlock when a push config was registered while a task status was being committed.
- A task stream no longer arms a new poll timer each time an event wakes it.
- With retention enabled, the in-memory store's cleanup no longer rescans the whole store for each batch it deletes, and no longer holds a write lock for more than 16 rows at a time, and frees expired tasks after releasing it. Other requests run between holds.
- With retention enabled, the in-memory store kept an event sequence counter for every task it had ever held. The counter is now dropped once the task is deleted, its events have expired and no delivery of it is pending or in progress.
- A stream whose client disconnected kept polling the event store every two seconds until the task next had an event, and every task that had ever been subscribed to stayed in the in-process broker. Both are released when the subscriber goes; the task and its other subscribers go on.

### Compatibility

- Move every `turul-a2a*` crate you depend on to 0.3 together; 0.2 and 0.3 types do not mix.
- Executors that do not use the cancellation token need no change. Code that hosts the server on its own Axum application, and every use of `A2aClient`, does.
- If you set `default-features = false` on `turul-a2a-auth`, which previously had no effect, you must now enable `aws_lc_rs` or `rust_crypto`, even if you only use API keys.
- An application that enables both the `aws_lc_rs` and `rust_crypto` backends of `jsonwebtoken` must install one at startup, or the first token validation panics. See the `turul-a2a-auth` README. This also affects earlier releases.

## [0.2.16] — 2026-11-20

### Added

- **`turul-a2a-client` builds for `wasm32-unknown-unknown`.** The HTTP+JSON client, including SSE streaming, runs on a JavaScript host (a browser or Node) through reqwest's `fetch` backend, with no async runtime. On wasm, `SseStream` and `TypedSseStream` are not `Send`, and the `grpc` feature does not build (tonic is native-only). In a browser, a server on another origin must send CORS headers. turul-a2a does not send them, so put a CORS layer or gateway in front. See ADR-033.

### Changed

- `turul-a2a-client` no longer depends on `tokio` (it never used it outside tests). Native behaviour and the native `SseStream`/`TypedSseStream` types (still `Send`) are unchanged.

### Verification

- New wasm test runs card discovery, a blocking send and a streaming send under Node against a live server. All three fail against a closed port. Workspace tests and the native client suite pass unchanged.

## [0.2.15] — 2026-11-18

### Security

- **`turul-a2a-auth` now requires `turul-jwt-validator` 0.3.5 or later.** Through 0.3.4, `JwtValidator` accepted a validly signed, unexpired token that had no `aud` claim, or no `iss` claim when an issuer was configured. `BearerMiddleware` therefore authenticated such tokens. They are now rejected (401 `invalid_token`). Tokens that previously passed without `aud`/`iss` will fail; issue tokens with both claims. A test now covers both cases.

### Changed

- **Breaking (source):** `PushDeliveryWorker::new` returns `Self` instead of `Result<Self, String>`. It could never fail. Remove the `?`, `.expect(..)` or `.map_err(..)` at the call site.
- docs.rs now builds every feature (gRPC, SQLite, PostgreSQL, DynamoDB, SQS, `compat-v03`) and marks feature-gated items. Previously only default features were documented.
- Rustdoc for every public item across the published crates: summary lines, `# Errors` sections and module headers. Comments that no longer matched the code are corrected.

### Fixed

- The gRPC service module doc gave the wrong tenant precedence. The proto `tenant` field wins over `x-tenant-id` metadata, as the code and ADR-014 already said.

### Compatibility

- No wire or storage schema changes. Callers of `PushDeliveryWorker::new` need the one-line change above.

### Verification

- `turul-a2a-auth` tests include tokens missing `aud` and `iss`; both are accepted on 0.3.4 and rejected on 0.3.5. The workspace suite passed, and docs.rs-style builds (nightly, `--cfg docsrs`, all features) produced no warnings.

## [0.2.14] — 2026-11-17

### Added

- **Agent card caching headers.** `GET /.well-known/agent-card.json` and `GET /extendedAgentCard` now send `Cache-Control: max-age=<n>` (the extended card adds `private`) and a weak `ETag` hashed from the card. A request whose `If-None-Match` matches gets `304 Not Modified` with no body (A2A v1.0.1 caching guidance). Set `max-age` with `A2aServerBuilder::agent_card_max_age` or `RuntimeConfig::agent_card_max_age`; the default is 5 minutes. See ADR-032.
- **`application/a2a-agent-card+json` on the well-known card.** A client whose `Accept` names this type (the agent card type of the Linux Foundation AI Catalog) gets it as the `Content-Type`. Other clients and other endpoints keep `application/a2a+json` / `application/json` negotiation unchanged.

### Changed

- `sha2` is now a default dependency of `turul-a2a`. Previously it was pulled in only by the SQL and DynamoDB backends.

### Compatibility

- No API removals and no wire or storage schema changes. `RuntimeConfig` gains `agent_card_max_age`. It is `#[non_exhaustive]`, so construction from `RuntimeConfig::default()` is unaffected.
- Card responses are now cacheable for 5 minutes by default. An agent whose card changes often should lower `agent_card_max_age`.

### Verification

- Agent card HTTP tests (caching headers, 304 revalidation, configurable max-age, media type by `Accept`, private extended card) passed.

## [0.2.13] — 2026-11-17

### Added

- **`AgentExecutor::validate_message`**, with `ValidationContext`. An agent can refuse a `SendMessage` or `SendStreamingMessage` before it is accepted. A2A v1.0.1 requires servers to validate input before processing. The hook runs on HTTP+JSON, JSON-RPC and gRPC, and on Lambda through the shared router. It runs after the framework's own request checks and before anything is written. Return `A2aError::InvalidRequest` naming the field and why. The caller gets HTTP 400 / JSON-RPC `-32602` / gRPC `INVALID_ARGUMENT`; no task is created, a continued task is left unchanged, nothing is enqueued, and `execute` is not called. The default accepts every message. Keep it cheap and free of side effects. See ADR-031.

### Compatibility

- Additive: `validate_message` is a provided trait method, so existing executors compile and behave as before. No wire format or storage schema changes.

### Verification

- Message-validation tests passed on HTTP+JSON, JSON-RPC, gRPC and the durable-queue path.

## [0.2.12] — 2026-11-16

### Fixed

- **DynamoDB: artifact items of a terminal task now get their `ttl` even when the push-config lookup fails.** The terminal write stamps the task's `ttl` onto its artifact and push-config items; a failed push-config scan (for example, on a deployment without push whose push-config table does not exist or is not granted) aborted the stamp before any item was written, so artifact items were never expired. The two lookups are now independent. The WARN `turul_a2a::retention_child_ttl_error` is still logged for the failed lookup. Artifact items left unstamped by earlier versions are not back-filled.

### Compatibility

- No API, wire format or storage schema changes.

### Verification

- New DynamoDB Local test (missing push-config table, artifact still stamped) failed before the fix; the DynamoDB storage suite passes.

## [0.2.11] — 2026-11-16

### Changed

- **Lambda invocations start no push fan-out.** 0.2.10 made each Lambda response wait for its push fan-out, webhook POSTs included, and that wait was billed. Now `LambdaA2aServerBuilder` installs no push dispatcher: a terminal commit writes its pending-dispatch marker atomically and the invocation returns. Delivery belongs to the DynamoDB Stream worker (`LambdaStreamRecoveryHandler`) and the scheduled worker (`LambdaScheduledRecoveryHandler`). This applies to HTTP requests, SQS executor jobs and the scheduled idle-task sweep. On non-DynamoDB backends the scheduled worker is the only delivery path, so pushes arrive on its schedule. See ADR-013.
- An executor still running when `LambdaA2aHandler::handle` has its response (work after it reported its result, such as a `TerminalHook`) is aborted at once, with no grace wait. This keeps the 0.2.10 guarantee that no storage request outlives its invocation.

### Removed

- `LambdaA2aServerBuilder::outbound_url_validator`. The request Lambda no longer delivers; pass the validator to the `PushDeliveryWorker::new` of your stream and scheduled workers instead. The builder's claim-expiry vs retry-horizon check is gone with it; `PushDeliveryWorker::new` does not run that check, so keep the workers' `claim_expiry` above `max_attempts × backoff_cap`.
- `AppState::settle_detached_work()` (added in 0.2.10). Nothing waits any more.

### Compatibility

- **Source break** for callers of `LambdaA2aServerBuilder::outbound_url_validator` or `AppState::settle_detached_work`: those calls no longer compile (see Removed).
- No wire format or storage schema changes. The long-lived server behaves as in 0.2.9; `InFlightRegistry` gains `wait_empty()` and `abort_all()`.
- A Lambda deployment with push enabled must run the stream or scheduled recovery worker, as ADR-013 already required; without one, pushes are never delivered.

### Verification

- New Lambda adapter tests prove that the HTTP, SQS and idle-sweep paths start no fan-out and leave the marker, that the stream worker then delivers the webhook POST and deletes the marker, and that an executor tail is aborted at return without waiting. All four failed against 0.2.10.

## [0.2.10] — 2026-11-16

### Fixed

- **Lambda: no storage or push request outlives its invocation.** Work a request left running after its response (the push fan-out, and an executor still running after it yielded) could be frozen with the execution environment. A DynamoDB request signed before the freeze was then sent after the thaw and rejected with `InvalidSignatureException: Signature expired`, failing the next request with a 500. `LambdaA2aHandler::handle` (and `handle_http_event_value`) and `handle_sqs`, and the scheduled idle-task sweep (`cancel_idle_tasks`), now give that work `timeout_abort_grace` (default 5 s) to finish before returning, then abort and await what remains. An aborted push fan-out keeps its pending-dispatch marker, so the stream or scheduled recovery worker redelivers it. See ADR-013.
- New `AppState::settle_detached_work()` in `turul-a2a` performs the wait, for adopters who drive the router directly from their own Lambda entrypoint.

### Compatibility

- Lambda responses can take longer: they now wait for the request's push fan-out, which includes webhook POSTs, for up to `timeout_abort_grace` in total.
- The wait covers every executor and push fan-out in the process. On Lambda, where an execution environment runs one invocation at a time, that is the invocation's own work.
- No wire format or storage schema changes. The long-lived server is unchanged apart from one detail: a push fan-out that is dropped now aborts its per-config deliveries.

### Verification

- New Lambda adapter tests prove that nothing a request started is still pending when `handle` returns, whether the work finishes within the grace or is aborted at it (push fan-out, executor tail, and the idle-task sweep's push fan-out). These tests failed before the fix.

## [0.2.9] — 2026-11-11

### Changed

- Rewrite the crate-level rustdoc front page of every published crate: a one-line summary, a compiling example, feature tables and onward links.
- Point package homepages and project links to Aussie Robots; add explicit API documentation links and review discovery metadata.


## [0.2.8] — 2026-11-07

### Added

- **Pre-terminal gates** in `turul-a2a-patterns`. A `PreTerminalGate` checks a skill's successful output (`GateContext { skill_id, params, output }`) before the executor makes the task terminal, and can veto it. `GatedHandler::new(skill_id, handler).gate(..)` wraps any `SkillHandler`: gates run in the order added after the inner handler returns `Ok`, and the first error becomes the handler's result. Register the wrapper like any other handler. Gates check the returned output only, not artifacts streamed through the sink. See ADR-030.
- `SkillError::Rejected { gate, reason }`: the typed veto. It maps to A2A `Internal` (the task ends `FAILED` with `rejected by <gate>: <reason>`), so a refused output is distinguishable from a handler fault.
- `SkillProgressSink::heartbeat()`: a provided no-op that records liveness without emitting an event, so a skill in a long silent step is not failed by a server's `executor_stall_timeout`. A sink bridging the server's `EventSink` delegates to `EventSink::heartbeat()`.

### Compatibility

- Additive. Existing sinks and handlers compile unchanged. `SkillError` is `#[non_exhaustive]`; an executor that maps it should add an arm for `Rejected` (the example agents map it to `A2aError::Internal`).
- The other crates are unchanged. No wire format or storage schema changes.

### Verification

- Patterns gate and sink tests passed.

## [0.2.7] — 2026-11-07

### Changed

- **SKILL.md follows the [Agent Skills specification](https://agentskills.io/specification).** `turul-a2a-patterns` no longer parses SKILL.md itself: the external `turul-agent-skills` crate loads and validates it, and `SkillCard` is projected from the loaded `turul_agent_skills::Skill`. The frontmatter holds only `name` (equal to the skill's directory name), `description` and `metadata`. A2A fields move to `a2a-*` metadata keys: `a2a-id`, `a2a-name`, `a2a-tags`, `a2a-examples`, `a2a-input-modes`, `a2a-output-modes` and `a2a-security-requirements` (lists as JSON array strings), and `a2a-max-tokens`, `a2a-temperature` and `a2a-top-p`. Schemas and provider config move to JSON files named by `a2a-input-schema`, `a2a-output-schema` and `a2a-provider-config` (e.g. `assets/input.schema.json`). An unknown `a2a-*` key is an error. See ADR-021.
- New constructors: `SkillCard::from_embedded(dir_name, skill_md, assets)` for skills compiled in with `include_str!` (loader diagnostics are errors); `SkillCard::from_skill(&skill, reader)`; and `SkillCard::try_from(&skill)`, which reads assets beside the loaded file. `to_agent_skill`, `render_prompt`, `validate_input` and `validate_output` are unchanged.
- Example skill directories follow their spec names (`demo` → `greet`, `check_invariants` → `check-invariants`, `validate_against_schema` → `validate-against-schema`, `echo_loud` → `echo-loud`). Advertised skill ids are unchanged; `a2a-id` keeps the ids a skill name cannot hold.
- `jsonschema` 0.59 → 0.60.

### Removed

- `SkillCard::parse` and the `serde_yaml` dependency. `ExecutionHints` no longer implements `Serialize` / `Deserialize`.

### Compatibility

- Breaking for `turul-a2a-patterns` users with their own SKILL.md files: migrate each file to the spec format above (`turul-skills validate <dir>` from `turul-agent-skills` checks the result) and replace `SkillCard::parse(text)` with `SkillCard::from_embedded(..)` or `SkillCard::try_from(&turul_agent_skills::load(dir)?.skill)`. Schema error locations are now `metadata.a2a-input-schema` / `metadata.a2a-output-schema`.
- The other crates are unchanged apart from dependency updates. No wire format or storage schema changes.

### Verification

- Patterns projection tests passed; every example SKILL.md passed `turul-skills validate`; Rust and Go interop clients passed against the skill example agents with unchanged skill ids.

## [0.2.6] — 2026-10-25

### Added

- **Idle-task timeout** (`A2aServerBuilder::idle_task_timeout(timeout)`, opt-in). A task whose status has been `INPUT_REQUIRED` or `AUTH_REQUIRED` for longer than `timeout` is committed `CANCELED`, with a status message saying no client input arrived in that time; task retention then deletes it like any finished task. If its executor is still running on the same instance, the executor is cancelled and aborted after `cancel_abort_grace`. Each server sweeps the store when built and then every `timeout / 4`, so a task is cancelled between `timeout` and `1.25 × timeout` after its last status change; several instances may share a store. A client message that lands in the same storage round trip as the cancel is lost to it. `SUBMITTED` and `WORKING` tasks are left to the executor lease. On DynamoDB each sweep scans the tasks table. See ADR-026.
- **Lambda:** `LambdaScheduledRecoveryHandler::with_idle_task_sweep(handler)` runs the same sweep on each scheduled tick, using the handler's `idle_task_timeout` (set through `RuntimeConfig`); the response reports `idleTasksCanceled` and `idleTaskErrors`. `LambdaA2aHandler::cancel_idle_tasks()` runs one sweep directly.

### Compatibility

- `A2aCancellationSupervisor` gains a required method, `supervisor_list_idle_client_held_tasks`. The four built-in backends implement it; a storage backend written outside this workspace must too.
- `ExecutorHeldTask` is renamed `SupervisedTask`.
- `RuntimeConfig` gains `idle_task_timeout` (default `None`). `LambdaScheduledRecoveryResponse` gains two counters.
- No storage schema or wire format changes.

### Verification

- Idle-task listing parity tests passed on in-memory, SQLite, PostgreSQL and DynamoDB Local; the idle sweep, Lambda scheduled-recovery and liveness suites passed.

## [0.2.5] — 2026-10-25

### Added

- **Executor lease** (`A2aServerBuilder::executor_lease(ttl)`, opt-in). When a task's turn starts, the task gets a lease that expires `ttl` later. Every instance renews the leases of the executors it runs, every `ttl / 3`, and clears a task's lease when its executor finishes its turn. Every instance also fails, every `ttl`, the `SUBMITTED` or `WORKING` tasks whose lease has expired. Each such task becomes `FAILED` with a status message saying the server running its executor stopped renewing the lease. Safe with several instances sharing storage and during rolling deploys. A dead instance's tasks are failed between `ttl` and `2 × ttl` after it stopped. See ADR-029.
  - Every instance sharing the store should run with the lease and the same `ttl`. Instance clocks must agree to within `ttl / 3`. An instance paused for longer than `ttl` loses its tasks to the other instances.
  - Tasks written without a lease (by an earlier release, by the AWS Lambda adapter, or by an instance without the option) are never failed this way. The Lambda adapter ignores the lease and stall options.
  - The renewal and reaper loops start in `build()`, so they run however the server is served, `into_router()` included. Build the server in the tokio runtime that serves it; `build()` returns an error when no runtime is running.
  - On DynamoDB each instance's reaper is a consistent-read `Scan` of the tasks table every `ttl`, so its cost grows with table size.
- **Stall detection** (`A2aServerBuilder::executor_stall_timeout(timeout)`, opt-in). An executor whose event sink commits nothing for `timeout` has its task `FAILED` with a "made no progress" message and is aborted after `timeout_abort_grace`. `EventSink::heartbeat()` counts as progress and writes nothing: an executor doing long silent work calls it at least once per `timeout`. Stall detection is paused while the executor's latest status is `INPUT_REQUIRED` or `AUTH_REQUIRED`, resumes if it goes back to `WORKING`, and ends once it commits a terminal state; a cancelled executor is left to the cancel.
- `A2aServerBuilder::cancel_abort_grace(d)` (default 5s): how long a cancelled executor may keep running before it is aborted. In 0.2.4 that deadline was `cancel_handler_grace`, which now only sets how long `CancelTask` waits before committing `CANCELED`.

### Changed

- **Retention no longer deletes unfinished tasks.** With a task TTL set, only `COMPLETED`, `FAILED`, `CANCELED` and `REJECTED` tasks past the TTL are deleted. `SUBMITTED`, `WORKING`, `INPUT_REQUIRED` and `AUTH_REQUIRED` tasks are kept however old. On DynamoDB a task item, its artifact items and its push-notification configs get their `ttl` attribute only once the task finishes, so a long-running task no longer loses artifact bodies or push callbacks to the TTL. A task a client abandons in `INPUT_REQUIRED` or `AUTH_REQUIRED` is now kept until it is cancelled or deleted. Without the executor lease, a task left `SUBMITTED` or `WORKING` by a dead process is also kept; enable the lease when you set a task TTL. Event retention is unchanged.

### Removed

- `A2aServer::fail_orphaned_tasks()` and `A2aServerBuilder::fail_orphaned_tasks_on_start()` (added in 0.2.4), and the `into_router()` panic that went with them. The executor lease replaces them and is not limited to one instance: replace the call with `.executor_lease(ttl)` on the builder.

### Fixed

- A blocking `SendMessage` whose task is cancelled while it waits now returns the `CANCELED` task within about `cancel_handler_grace`, on the same instance or across instances. Before, it waited until `blocking_task_timeout` plus `timeout_abort_grace`. The same applies to a task failed by stall detection.

### Compatibility

- **Breaking storage step (SQLite and PostgreSQL):** table `a2a_tasks` gains a nullable column `lease_expires_at` (`BIGINT` on PostgreSQL, `INTEGER` on SQLite; epoch microseconds). No other table changes. A store created by an earlier release keeps working as long as `executor_lease` is off. Before enabling it, either re-create the store or add the column yourself:
  - PostgreSQL: `ALTER TABLE a2a_tasks ADD COLUMN IF NOT EXISTS lease_expires_at BIGINT;`
  - SQLite: `ALTER TABLE a2a_tasks ADD COLUMN lease_expires_at INTEGER;`

  The framework never alters an existing table. Its table creation only creates what is missing (`CREATE TABLE IF NOT EXISTS`), is safe on an empty schema and changes nothing on a second run; `assume_schema_initialized = true` skips it.
- DynamoDB: no table change. A lease is a separate item in the tasks table, which task reads ignore. Items written by an earlier release keep the `ttl` they were written with.
- `A2aCancellationSupervisor` drops `supervisor_list_executor_held_tasks` and gains two required methods, `supervisor_renew_executor_leases` and `supervisor_list_expired_executor_leases`. The four built-in backends implement them; a storage backend written outside this workspace must too.
- Adopters who set `cancel_handler_grace` to get a longer or shorter abort deadline in 0.2.4 now set `cancel_abort_grace` instead.
- No wire format changes. The lease never appears on a task.

### Verification

- Lease and terminal-only retention parity tests passed on in-memory, SQLite, PostgreSQL and DynamoDB Local, including DynamoDB lease items ignored by task reads, renewals concurrent with task writes, and artifact/push-config TTL stamping.
- Lease, stall, cancellation, executor-panic, end-to-end TCP, gRPC, spec-compliance and stream-contract suites passed; the full workspace suite, clippy on every storage feature and gRPC, rustdoc and `cargo package` passed.
- Basic task operations passed on a PostgreSQL store created by 0.2.4 with the lease off.

## [0.2.4] — 2026-10-25

### Added

- `A2aServer::fail_orphaned_tasks()` and the builder option `A2aServerBuilder::fail_orphaned_tasks_on_start()`. At startup they fail every task that a previous server process left `SUBMITTED` or `WORKING`, on every tenant. Each such task becomes `FAILED`, with a status message saying the server restarted while it was running. Tasks waiting on the client (`INPUT_REQUIRED`, `AUTH_REQUIRED`) and finished tasks are left alone. Running it again fails nothing new. This is opt-in, and it is **for single-instance deployments only**: with several instances sharing storage it would fail tasks a live instance is running. That includes the overlap of a rolling deploy, so use a stop-first rollout. With the builder option, `bind()` and `run()` reconcile before listening. With the builder option set and the router served yourself, `into_router()`, `into_routers()` and `into_tonic_router()` panic unless you have awaited `fail_orphaned_tasks()` first. See ADR-028.

### Changed

- `CancelTask` now stops an executor that ignores cancellation. Once `cancel_handler_grace` has passed, the executor is aborted. Before this release the task became `CANCELED` while the executor kept running and kept doing its work.
  - **Cross-instance:** the instance running the executor applies the same grace after it sees the cancel.
  - **Cooperating executors:** an executor that acknowledges the cancel through its sink is not aborted and can finish its cleanup. Raising `INPUT_REQUIRED` or `AUTH_REQUIRED` earlier does not count as an acknowledgement.
  - **Disconnects:** a `CancelTask` whose client disconnects during the grace wait still ends with the task `CANCELED`.
  - **Action for adopters:** an executor that needs longer than the grace before it acknowledges should get a larger `cancel_handler_grace`. Work an executor spawned separately (`tokio::spawn` inside `execute`) is not stopped by the abort.
- `run_cross_instance_cancel_poller` takes the abort grace as a new argument.

### Fixed

- An executor that panics now leaves its task `FAILED` with the message "executor panicked", the same outcome as `execute` returning an error. A blocking `SendMessage` returns that task instead of an internal error. Before this release the task stayed `WORKING`.

### Compatibility

- `A2aCancellationSupervisor` has a new required method, `supervisor_list_executor_held_tasks`, which returns `ExecutorHeldTask` rows built with `ExecutorHeldTask::new`. The four built-in backends implement it; a storage backend written outside this workspace must add it.
- Direct callers of `run_cross_instance_cancel_poller` must pass the new `abort_grace` argument.
- No wire format changes.

### Verification

- Workspace tests, clippy on every storage feature and gRPC, rustdoc and `cargo package` passed.
- Storage tests passed on SQLite, PostgreSQL and DynamoDB Local, including the new orphan listing.
- Cancellation, executor-panic and orphan-reconciliation suites passed, including end-to-end runs over TCP.

## [0.2.3] — 2026-10-23

### Changed

- The well-known agent card (`/.well-known/agent-card.json`) follows the same `Accept` rule as every other HTTP+JSON response: a client that asks for `application/a2a+json` gets it, and other clients get `application/json` as before. This holds with or without `A2A-Version` and under `compat-v03`.
- HTTP+JSON responses now carry `Vary: Accept` (`Vary: Accept, A2A-Version` under `compat-v03`, except on the agent card), so a CDN or gateway cache in front of the server keeps the two media types apart. JSON-RPC responses are unchanged.

### Compatibility

- Clients that do not ask for `application/a2a+json` get the same media type and body as before.

### Verification

- Media-type and `Vary` tests pass with and without `compat-v03`.

## [0.2.2] — 2026-10-23

### Fixed

- JSON-RPC responses are `application/json` again, as the spec requires for that binding. 0.2.0 and 0.2.1 labelled them `application/a2a+json`, which the official Go SDK (a2a-go) rejects when a streaming call is refused with an error, for example subscribing to a completed task.
- HTTP+JSON responses follow the client's `Accept` header: `application/a2a+json` when `Accept` names that type, or when `Accept` is absent, `*/*` or `application/*` and the request was sent as `application/a2a+json`; otherwise `application/json`.

### Compatibility

- An HTTP+JSON client that relied on getting `application/a2a+json` without asking for it now receives `application/json` with the same body. Send `Accept: application/a2a+json` to keep the registered type.

### Verification

- Go SDK interop suite (a2a-go v2.7.0) passes, with error tests now asserting the specific A2A error; it fails against 0.2.1. Python SDK interop suite passes.

## [0.2.1] — 2026-10-23

### Added

- `turul_a2a_types::ErrorInfo`: the `google.rpc.ErrorInfo` JSON object (`@type`, `reason`, `domain`, string `metadata`). Use it to put a machine-readable failure cause in a task's data part, or to read one, instead of hand-copying the shape. Deserializing rejects any other `@type`.

### Changed

- The server's error details (A2A errors and auth failures) are built through `ErrorInfo`. The bytes on the wire are unchanged.
- `turul-a2a-client` takes the error reason from the detail typed as `google.rpc.ErrorInfo`, wherever it sits in `details`, and no longer from an untyped first entry.

### Compatibility

- A server that sends an error detail without the ErrorInfo `@type` now yields `A2aClientError::reason() == None` where 0.2.0 returned its `reason`. turul-a2a servers always send the `@type`.

### Verification

- Byte-exact fixtures on the HTTP and JSON-RPC error bodies (A2A and auth errors) pass.

## [0.2.0] — 2026-10-23

A minor-version bump because this release breaks public APIs and the wire contract: Cargo treats 0.1 → 0.2 as incompatible, so dependents opt in explicitly. Brings the framework to **A2A v1.0.1** on all three transports (HTTP+JSON, JSON-RPC, gRPC) after a full audit of the code and its tests against the specification and the ADRs. Many of the changes alter what goes on the wire, so read **Compatibility** before upgrading. 0.1.33 to 0.1.36 were never published; their changes are included here.

### Compatibility (read first)

- **Persistent stores must be re-created.** Task state is now stored as the proto wire name (`TASK_STATE_WORKING`, …) instead of a Rust Debug name. The SQLite/PostgreSQL `a2a_tasks` table gains a `status_timestamp` column, and DynamoDB allocates event sequences from a counter item. There is no migration and no dual reading: drop the `a2a_*` tables (or DynamoDB tables) and let the framework re-create them, or add `status_timestamp TEXT NOT NULL` (PostgreSQL: `TEXT COLLATE "C" NOT NULL`) yourself if you use `assume_schema_initialized`. Re-run in-flight tasks rather than migrating them.
- **Agent cards must declare the capabilities they use** (spec §3.3.4: "false or not present" means unsupported). `AgentCardBuilder` leaves them unset, so call `.streaming(true)`, `.push_notifications(true)` and/or `.extended_agent_card(true)`. Otherwise SendStreamingMessage/SubscribeToTask and GetExtendedAgentCard return `UnsupportedOperationError`, and push-config operations, including an inline `taskPushNotificationConfig` on a send, return `PushNotificationNotSupportedError`.
- **Error codes follow the v1.0.1 table** (§5.4): `TaskNotCancelable` and `ContentTypeNotSupported` are HTTP 400 (were 409/415); `InvalidAgentResponse` is HTTP 500 (was 502); `PushNotificationNotSupported` and `ExtendedAgentCardNotConfigured` are gRPC `FAILED_PRECONDITION` (were `UNIMPLEMENTED`). Several errors share HTTP 400, so match on `ErrorInfo.reason`, which `A2aClientError::reason()` exposes.
- **JSON-RPC `error.data` is an array** of `@type`-tagged details: read `error.data[0].reason`.
- **Streams open with the `Task`.** Both `SendStreamingMessage` and `SubscribeToTask` start with a `Task` snapshot, followed only by events newer than it. Subscribe no longer replays history. Streams close on a terminal state **or INPUT_REQUIRED**, and stay open across AUTH_REQUIRED. `Last-Event-ID` / `a2a-last-event-id` resume is removed and SSE events carry no `id:`; to reconnect, subscribe again and you get a fresh snapshot. `turul-a2a-client`'s `subscribe_to_task` / `subscribe_to_task_raw` (HTTP and gRPC) lose their `last_event_id` parameter.
- **Push webhook body** is a `StreamResponse`: `{"task": <Task>}` with `Content-Type: application/a2a+json`. Receivers must read `body.task`. `X-Turul-Push-Token` and `Authorization` are unchanged.
- **Required extensions:** a required extension the client did not activate returns `ExtensionSupportRequiredError` (-32008, HTTP 400, gRPC `FAILED_PRECONDITION`), not `UnsupportedOperationError`. This applies to every A2A operation on every transport; agent-card discovery is exempt.
- **gRPC calls must send `a2a-version` metadata** (for example `grpcurl -H 'a2a-version: 1.0'`); `A2aGrpcClient` already does. Missing or unsupported values return `FAILED_PRECONDITION` / `VERSION_NOT_SUPPORTED`.
- **ListTasks:**
  - ordering is by status timestamp, most recent first, so artifact and history writes no longer move a task;
  - page tokens from earlier releases are rejected;
  - `pageSize` outside 1..=100 returns InvalidRequest instead of being clamped;
  - a negative `historyLength` is rejected on every operation.
- **Timestamps** are serialised RFC 3339 with `Z`, for example `2026-10-22T10:11:13.794556Z` (previously `+00:00`), and are now present on every status. Generated `google.protobuf.Timestamp` fields have the type `turul_a2a_proto::Timestamp`.
- **Auth failure bodies** (401/403) now carry a code and a human-readable message, as every A2A error must:
  - HTTP is `{"error":{"code","status","message","details":[ErrorInfo]}}`;
  - on `/jsonrpc` (and the v0.3 root path under `compat-v03`) it is a JSON-RPC error with custom code -32040 (unauthenticated) or -32041 (forbidden);
  - on gRPC the Status message is readable.

  The stable kind moves from the bare `"error"` string to `ErrorInfo.reason` (upper snake case, for example `INVALID_TOKEN`) in the `turul-a2a` domain. A request with no credentials gets a bare `WWW-Authenticate` challenge with no `error` code (RFC 6750 §3.1).
- **JSON responses are labelled `application/a2a+json`** (spec §11.1); v0.3 requests under `compat-v03` and the well-known agent card keep `application/json`.
- **Message parts are checked against `AgentCard.defaultInputModes`:** a part whose `mediaType` is set and not accepted is refused with `ContentTypeNotSupportedError` before any task is created. `*/*` and `type/*` act as wildcards; untyped parts, and agents that declare no input modes, are unaffected. Agents that receive typed parts must list those types.
- **Source-level API changes:**
  - `A2aStorageError::TerminalState` and `InvalidTransition` carry the task id;
  - `A2aStorageError` gains `InvalidListRequest`;
  - `QueuedExecutorJob` and `SpawnScope` are `#[non_exhaustive]`; build them with `QueuedExecutorJob::new` / `SpawnScope::from_queued_job`;
  - `DeliveryOutcome::GaveUp` gains `retained_until`;
  - `DeliveryErrorClass::{ConfigDeleted, TaskDeleted}` are removed (deletion is `AbandonedReason`);
  - `turul_a2a::streaming::replay`, `turul_a2a::storage::terminal_cas`, `grpc::streaming::LAST_EVENT_ID_METADATA`, `push::ssrf_decide` / `push::ssrf::decide` (use `ssrf::check_url` + `ssrf::pick_destination`), `compat_v03::root_post_compat_mode` and `in_flight::poll_once_for_tests` are removed;
  - `DeliveryTargetLookup` is `#[non_exhaustive]`; build it with `DeliveryTargetLookup::new`;
  - `AuthFailureKind::body_string` and `MiddlewareError::wire_body_string` are replaced by `reason()`, which returns the upper-case `ErrorInfo.reason`;
  - `turul-a2a-patterns` `SkillCard` no longer implements `Serialize`/`Deserialize`, and `SkillCard::parse` is the only constructor;
  - client `ListTasksParams` gained fields, so struct literals need `..Default::default()`.
- **turul-a2a-client SSE** yields `Err(A2aClientError::Json)` for an event that is not JSON, where before it was silently skipped.

### Added

- `A2aServer::into_routers()` (feature `grpc`): HTTP and gRPC routers over one shared server state. `A2aServer::bind()` returns a `BoundA2aServer` whose `local_addr()` reports the bound address (port 0 supported).
- `ExecutionContext` gains:
  - `accepted_output_modes` (from `SendMessageConfiguration.acceptedOutputModes`);
  - `request_metadata` (from `SendMessageRequest.metadata`);
  - `activated_extensions` (the URIs the client activated that the agent advertises).

  All three are set on the blocking, streaming and durable-queue paths.
- **Push delivery:**
  - `push_read_timeout`, `push_config_cache_ttl` (opt-in; default off) and `push_failed_delivery_retention` (default 7 days) now take effect;
  - `outbound_url_validator` setters on `A2aServerBuilder` and `LambdaA2aServerBuilder` install a webhook URL allowlist;
  - an inline push config is honoured on SendStreamingMessage.
- **Wire:**
  - `application/a2a+json` request bodies are accepted;
  - the version can be given as a `?A2A-Version=` query parameter;
  - `POST /tasks/{id}:subscribe` is accepted alongside GET;
  - HTTP error bodies carry the AIP-193 `status` field;
  - ListTasks honours `statusTimestampAfter`;
  - gRPC ListTasks honours `includeArtifacts`.
- `TaskState::wire_name()` / `from_wire_name()` and `state_machine::TERMINAL_STATES` as the single owner of state names; `turul_a2a::profiles::{SKILL_ID_METADATA_KEY, SKILL_PARAMS_METADATA_KEY}`; client `ListTasksParams` gains `history_length`, `include_artifacts` and `status_timestamp_after`.

### Fixed

- `SendStreamingMessage` honours `message.taskId`, so multi-turn conversations work over streaming:
  - an unknown task → `TaskNotFoundError`;
  - a terminal task → `UnsupportedOperationError`;
  - a mismatched `contextId` is rejected, and a missing one is taken from the task.

  Blocking send to a terminal task also returns `UnsupportedOperationError`, where it used to return -32602, and so does a follow-up to a task that is SUBMITTED or WORKING (accepting those is optional in the spec), where it used to return InvalidRequest.
- A follow-up message while the previous turn's executor is still running is refused before anything is written. Previously the task was left stuck in WORKING.
- An executor that calls `require_input` / `require_auth` and then returns `Ok` leaves the task interrupted; it used to be forced to FAILED.
- `AgentExecutor::extended_agent_card` and the executor on gRPC sends now receive the caller's claims.
- A storage error mid-stream ends HTTP+SSE and JSON-RPC streams with an error frame instead of closing them silently.
- SQLite/PostgreSQL no longer return a non-empty `nextPageToken` on the final page when the count is an exact multiple of the page size (tasks and push configs).
- **DynamoDB:**
  - pending-dispatch markers are written, so the terminal-push recovery path works (the existence check used the wrong key);
  - concurrent event writers get distinct sequences;
  - ListTasks pages through the whole table.
- PostgreSQL: concurrent event writes to one task no longer collide on the primary key.
- Push:
  - a delivery stops once its config or task is deleted;
  - a TLS handshake failure gives up immediately;
  - a non-https URL in production is recorded as `Abandoned(NonHttpsUrlInProduction)`;
  - the allowlist and scheme checks run before DNS resolution.
- The hard blocking-send deadline aborts an executor that ignored cancellation even when another writer committed the terminal first.
- turul-a2a-client:
  - SSE parsing follows the W3C format (CRLF/CR line endings, multi-line `data:`, UTF-8 split across chunks);
  - ids are percent-encoded in paths;
  - `discover` / `fetch_agent_card` send `A2A-Version`.
- Examples: `streaming-agent` starts its artifact with `append=false`; `remote-delegate-agent` forwards the caller's activated extensions; smoke tests run the built binary on an OS-assigned port.
- `turul-a2a-patterns` ships its LICENSE files.
- Runtime strings and published `Cargo.toml` comments no longer cite internal ADR numbers.

### Changed

- Dependencies: `turul-rpc` 0.2, `turul-jwt-validator` 0.3, `jsonwebtoken` 11, `sha2` 0.11, `base64` 0.23, `jsonschema` 0.59; every manifest uses `workspace = true`; unused `tower-http`, `rsa`, `futures` and `prost-types` dropped; `sha2` only with a persistent backend. JSON-RPC requests with `"id": null` are now accepted (JSON-RPC 2.0 §4.2).
- The workspace `[profile.release]` sets `lto = "fat"` and `codegen-units = 1` for the example and Lambda binaries.
- The vendored `a2a.proto` is re-synced with upstream (comment-only changes).
- `compat-v03` is documented as supporting Strands Agents clients, which pin a2a-sdk 0.3.x.

### Verification

Workspace tests (1,189) passed with default features and with gRPC + SQS. Storage parity passed on in-memory, SQLite (88), PostgreSQL (87) and DynamoDB Local (108). New cross-transport stream-contract and capability suites cover HTTP, JSON-RPC and gRPC. Clippy `-D warnings` is clean on eight feature sets on nightly and stable. `cargo doc` and `cargo package` of all seven publish crates are clean.

## [0.1.32] — 2026-06-10

### Fixed

- A PostgreSQL-only build (`--features postgres` without sqlite/dynamodb) emitted dead-code warnings for the internal TEXT-column JSON helpers in the artifact-separation module, which the SQLite/DynamoDB backends use but PostgreSQL (JSONB) does not. The helpers are now gated to `any(feature = "sqlite", feature = "dynamodb")`, so every single-feature build is warning-free. No runtime or API change; dependents never saw these warnings.

## [0.1.31] — 2026-06-10

### Fixed

- A default-feature build of `turul-a2a` (in-memory backend only) emitted dead-code warnings for the internal artifact-separation helpers, which are consumed solely by the feature-gated SQLite/PostgreSQL/DynamoDB backends. The module is now gated to those features, so a default build is warning-free. No runtime or API change; dependents never saw these warnings (cargo suppresses dependency warnings).

## [0.1.30] — 2026-06-10

### Changed

- Storage backends now persist task artifacts as separate records instead of inlining them in the task blob (see ADR-027). Status transitions no longer rewrite artifact bodies: on every persistent backend a `submitted → working → completed` step writes only the small task record, not the (potentially large) artifacts. On DynamoDB this removes the dominant write-amplification term — a task carrying a 100 KB artifact previously rewrote that artifact on every status step, in a transactional (double-WCU) put. Read shape is unchanged: `get_task` and `list_tasks` return byte-identical `Task` values, with artifacts rehydrated transparently.

### Added

- New artifact storage per backend: SQLite/PostgreSQL gain an `a2a_task_artifacts` table; DynamoDB stores artifact items in the existing events table under an `art|`-namespaced partition key carrying the task TTL. Both are created/used automatically — **no operator action and no data migration**. Pre-existing tasks keep their inline artifacts and read correctly; they migrate to the separated layout the first time the task is written in full.
- `list_tasks` with `includeArtifacts = false` (the default) no longer reads artifact bodies at all, lowering read cost on artifact-heavy tables.

### Compatibility

- Backward-compatible patch. Wire contract is unchanged; no adopter code changes. The persisted storage **layout** changes: SQL backends auto-create a new table, DynamoDB writes artifact items under a new partition namespace. Reads remain backward compatible with pre-0.1.30 rows.
- **Rollback caveat:** a task written under 0.1.30 stores its artifacts as separate records with an artifact-free task blob. Rolling a deployment back to a pre-0.1.30 release would read those tasks without their artifacts (the old code only reads inline bodies). Deployments with short task TTLs carry low exposure; if you must roll back with long-lived tasks present, expect artifact-less reads for tasks written under 0.1.30 until they age out.

### Verification

- In-memory and SQLite artifact-separation parity suites pass live, plus a SQLite shape assertion that a status transition does not rewrite the artifact row. DynamoDB verified live against DynamoDB Local: all artifact-separation scenarios pass, including a shape assertion that the task item carries no artifact bodies and a status transition leaves the artifact item untouched. PostgreSQL has the analogous implementation and is compile-verified; no live PostgreSQL was available this cycle.

## [0.1.29] — 2026-06-02

### Fixed

- PostgreSQL push-delivery: `record_delivery_claim` and `increment_delivery_attempt` decoded the `delivery_attempt_count` column (declared `INTEGER`/INT4) as `i64`, which sqlx rejects as a type mismatch (`i64` is not compatible with `INT4`). Both sites now decode `i32`, matching the column type, the write path, and the other read site. This only affected the PostgreSQL backend's push-delivery claim/attempt paths; no schema migration is required.

### Verification

- Verified live against a real PostgreSQL server: the full `storage::postgres` suite passes (70 passed, 0 failed) — all push-delivery tests plus the retention-cleanup tests, with no INT4/i64 decode mismatch remaining.

## [0.1.28] — 2026-06-02

### Fixed

- Retention cleanup now actually runs. `cleanup_expired` was documented to delete expired events but was a no-op on every backend (in-memory, SQLite, PostgreSQL, DynamoDB) and was never invoked. It now deletes expired **events and tasks** on the in-memory, SQLite, and PostgreSQL backends using age-based, state-independent expiry: events past the event TTL and tasks past the task TTL are reaped regardless of `TaskState`. Setting a non-zero task TTL can therefore reap long-running live tasks — size the window above your longest expected task lifetime, or leave it `0`. DynamoDB continues to reap via engine-native TTL (`cleanup_expired` stays `Ok(0)`).

### Added

- `RetentionConfig` (`turul_a2a::storage::RetentionConfig`): backend-agnostic `task_ttl_seconds` / `event_ttl_seconds` (`0` = no expiry; default for SQL and in-memory backends) plus `cleanup_batch_size` (default 1000). Cleanup deletes in committed batches of that size, looping until drained, so a large backlog never holds one long transaction or the in-memory write lock for the whole sweep.
- `.with_retention(RetentionConfig)` on the in-memory, SQLite, and PostgreSQL storage backends configures the TTL window the backend reaps to. The backend is the single source of truth for retention.
- `A2aServer::builder().maintenance(interval)`: opt-in background loop that calls `cleanup_expired` on a fixed cadence. **Off by default** — existing servers see no behaviour change. TTLs come from the storage backend's `RetentionConfig`, not this method.
- `turul_a2a_aws_lambda::handle_maintenance_trigger(event, event_store)`: discrete maintenance entry point for serverless deployments, invoked by an EventBridge Scheduler cron. Lambda runs no background loop; the operator owns the schedule.

### Compatibility

- Backward-compatible patch. New API (the config type, per-backend `.with_retention()`, the builder maintenance method, and the Lambda handler) is additive. SQL and in-memory backends default to no expiry, so retention stays inert until a TTL is configured and the maintenance trigger is wired. `DynamoDbConfig` keeps its existing `task_ttl_seconds` / `event_ttl_seconds` fields unchanged.
- DynamoDB behaviour is unchanged: it keeps its 24h task/event TTL defaults and reaps items via native table TTL. Items are reaped only if the TTL attribute is provisioned on the table — legacy rows written without it will not expire until rewritten or backfilled.

### Verification

- In-memory, SQLite, and PostgreSQL retention parity tests passed live, including batched draining beyond `cleanup_batch_size` (the `ctid IN (… LIMIT n)` path on PostgreSQL) and age-based reaping of terminal tasks. DynamoDB cleanup is engine-native (`Ok(0)`) and exercised at compile only.

## [0.1.27] — 2026-05-26

### Fixed

- DynamoDB backend: task rows now retain their `ttl` attribute across status and content updates. Previously the status-update write path replaced the task item without re-writing `ttl` (and `tenant`/`taskId`); since DynamoDB `PutItem` is whole-item replacement, the TTL set at creation was dropped on the first transition, so task rows never expired even with table TTL enabled. The same write also dropped the `tenant` attribute that `list_tasks` filters on, so updated tasks could disappear from listings. All task writes now route through a single item builder.

### Changed

- DynamoDB default `task_ttl_seconds` lowered from 7 days to 1 day. Adopters relying on the previous default get shorter task retention; set `DynamoDbConfig.task_ttl_seconds` explicitly to override (`0` disables expiry).

### Compatibility

- Patch release. No public API change. Existing rows written before this release have no `ttl` attribute and will not expire until rewritten — backfill separately if bounded retention is required.

### Verification

- DynamoDB unit + shape tests passed (`cargo test -p turul-a2a --features dynamodb --lib -- storage::dynamodb`); clippy and fmt clean.

## [0.1.26] — 2026-05-23

### Changed

- `examples/skill-manifest-ollama-agent` now depends on published `turul-llm-core` and `turul-llm-ollama` crates from crates.io instead of a pinned git dependency.
- No publishable `turul-a2a-*` crate depends on `turul-llm-*`; provider integrations remain example-only. See ADR-023.

### Compatibility

- Patch release. No public API change for published crates.

## [0.1.25] — 2026-05-23

### Changed

- MSRV raised from 1.85 to 1.94. Downstream adopters must build with Rust ≥ 1.94; CI runners and Lambda toolchain images need the corresponding update.
- Updated `sqlx` to 0.9. Feature shape changed: replace `runtime-tokio-rustls` with `runtime-tokio` + `tls-rustls-aws-lc-rs`. Storage code adjusted for the new query-safety API.
- Updated `jsonschema` to 0.46. Validation error path handling adjusted.
- Refreshed AWS SDK / Lambda / `tonic` dependencies to versions unlocked by the new MSRV.

### Compatibility

- Patch release. No `turul-a2a-*` public API change; the breaking change for adopters is the MSRV requirement.

### Verification

- Workspace fmt, clippy, and tests passed.
- SQLite storage parity (66 tests) and schema-validation tests passed.

## [0.1.24] — 2026-05-23

### Changed

- Refreshed workspace dependencies to latest SemVer-compatible versions: `serde_json`, `tokio`, `tower-http`, `reqwest`, `aws_lambda_events` (`1.1` → `1.2`), `lambda_http`, `lambda_runtime`.

### Compatibility

- Patch release. No public API change.

### Verification

- Workspace fmt, clippy, and tests passed.

## [0.1.23] — 2026-05-23

### Added

- `examples/remote-delegate-agent` — server-side delegating agent: an `AgentExecutor` that owns an `A2aClient` and forwards inbound messages to a configured upstream A2A agent, re-emitting its artifacts. Pairs by default with `skill-manifest-ollama-agent` on `:3010`. Contract documented in the crate README (discovery, request forwarding, task/artifact mapping, error mapping, timeout, auth-not-forwarded, streaming-deferred).
- Python / Go / Rust interop clients for `remote-delegate-agent` under `examples/interop-clients/remote-delegate/`.
- ADR-024 (Proposed) — `TypedSkillHandler` trait sketch with concrete promotion criteria. No code shipped.
- ADR-025 (Proposed) — deferred composition patterns (graph engine, swarm, agent-as-LLM-tool adapter, A2A↔MCP bridge, executor helper, streaming passthrough) each with a falsifiable escalation trigger.

### Changed

- `examples/skill-manifest-ollama-agent` greet skill handler now uses typed `GreetInput` / `GreetOutput` structs while keeping `SKILL.md` schemas authoritative; new tests pin the structs to the manifest.
- `examples/skill-manifest-ollama-agent` LLM call now goes through `turul-llm-core` + `turul-llm-ollama` from the sibling `turul-llm` repo via a pinned git revision (no publishable `turul-a2a-*` crate depends on `turul-llm-*`). See ADR-023.
- Showcase examples switched from tuple-newtype bridge wrappers to named-field structs for readability. The named-field rule is now enforced by the `adr-review` subagent. Library-internal primitive newtypes are unaffected.
- ADR-022's adopter surface re-exported through the stable `turul_a2a::profiles` module; the dispatcher module is now `#[doc(hidden)]`.

### Compatibility

- Patch release. No public API change.

### Verification

- Workspace fmt, clippy, and tests passed.
- Interop client matrix now covers 6 agents × 3 languages, all smoke-verified.

## [0.1.22] — 2026-05-23

### Added — A2A skill-invocation dispatcher profile

- A new wire-affecting A2A profile extension: clients activate it by sending the standard `A2A-Extensions` request header carrying `https://turul.dev/a2a/extensions/skill-invocation/v1`; the server routes by `Message.metadata["a2a.skillId"]` + `["a2a.skillParams"]`, echoes the activated URI on the response, and rejects required-but-missing extensions with `UnsupportedOperationError`. Wired into HTTP (`/message:send` + `/message:stream`), JSON-RPC, and gRPC (`SendMessage` + `SendStreamingMessage`).
- Adopter surface: `turul_a2a::profiles::SKILL_INVOCATION_PROFILE_V1` (URI constant) and `turul_a2a::profiles::A2A_EXTENSIONS_HEADER` (`"a2a-extensions"`). Both re-exported from a stable `profiles` module; the underlying dispatcher module is internal.
- New `AgentCardBuilder::extension(AgentExtension)` — additive setter for declaring advertised extensions in the agent card.
- Rationale and contract: see ADR-022 (Accepted).

### Added — showcase agent + interop clients for the dispatcher profile

- `examples/skill-dispatch-profile-agent/` (port 3015) — multi-skill agent with `echo_loud` + `reverse` skills (both SKILL.md-backed). Advertises the profile URI; reads `Message.metadata["a2a.skillId"]` + `["a2a.skillParams"]` for routing per ADR-022 §2.3. 9 tests (5 unit + 4 smoke).
- `examples/interop-clients/skill-dispatch-profile/{python,go,rust}/` — three per-language clients exercising the dispatcher end-to-end (header activation + metadata-keyed routing + response echo verification). All three smoke-verified.
- `examples/interop-clients/CLIENT_MATRIX.md` grows the new row; matrix is now 5 agents × 3 languages = 15 cells, all manually verified.

### Added — `turul-a2a-client::A2aClient::with_extensions`

- Additive `pub` builder method on `A2aClient` for sending the `A2A-Extensions` HTTP header alongside outbound requests. Enables Rust adopters to activate server-side profile extensions (e.g. the skill-invocation dispatcher) ergonomically without dropping to a raw HTTP client. ~15 LOC patch; zero existing API changed; all 20 `client_tests` still pass.

### Revised — ADR-023 disposition

- ADR-023 (LlmClient abstraction) revised from "Proposed" to **Accepted with cross-repo decision**: the LLM-client abstraction lives in a separate `turul-llm` GitHub repo, not in this workspace. `turul-a2a` stays provider-neutral; examples MAY optionally consume `turul-llm` crates once that repo ships its first stable releases. Until then, provider calls stay example-local. Original §4 trait sketch and §7 open questions preserved as seed material for `turul-llm`'s own design ADRs.

### Internal

- New `.claude/agents/adr-review.md` subagent codifies the precommit ADR-compliance review (comment-style, dep-direction, newtype bridge, async_trait ergonomics, SKILL.md coverage, wrapper-API policy, generated-artifact contamination, public-API parity).
- Comment-style rule tightened in `CLAUDE.md` + `AGENTS.md`: no ADR / section / phase / wave / step references in source comments, rustdoc, or test comments. ADR refs remain permitted in commit messages, CHANGELOG entries, ADR cross-refs, and READMEs.

## [0.1.21] — 2026-05-23

### Added — `turul-a2a-patterns` skill-pattern crate (ADR-021)

- New **path-only** workspace crate `crates/turul-a2a-patterns/` (`publish = false`, `version.workspace = true`) hosting reusable A2A skill-authoring abstractions. Per ADR-021 §2.1 / §4.1, the crate is intentionally NOT published until §4 gates clear (two real adopters + dispatcher decision + test coverage + downstream impact survey). The crate is consumed today by example agents via workspace path.
- Public surface (six primary + one Q5-resolved additive):
  - `SkillHandler` — `#[async_trait]` async trait; impls write plain `async fn run(&self, params, sink) -> Result<Value, SkillError>`.
  - `SkillProgressSink` + `ProgressState` (non-terminal states only, `#[non_exhaustive]`) + `SinkError` (`Closed` / `Backend`) — `#[async_trait]` for adopter ergonomics (no visible `Pin<Box<dyn Future>>`).
  - `SkillRegistry` trait + `InMemorySkillRegistry` impl; `register_manifest(card, handler)` is the canonical path.
  - `SkillCard` + SKILL.md manifest parser (camelCase frontmatter, JSON Schema 2020-12 strict-reject-unknown-keywords, `{{ var }}` template grammar with dotted paths, missing-variable structured error). Three-section frontmatter: discovery / provider-neutral execution metadata / opaque `providerConfig`.
  - `SkillDescriptor` — single source of truth for `params_schema` (derived from manifest input schema for manifest-backed skills; supplied once at registration for programmatic skills; never adopter-fillable independently).
  - `SkillError` — two variants only (`InvalidRequest`, `Internal`).
  - `TerminalHook` + `SkillOutcome` — Q5-resolved minimal generic variant. `#[async_trait]`. No framework-level isolation/timeout semantics in v1 (richer extractor-registry variant remains deferred pending the dispatcher ADR).
  - `validate_json(schema, instance) -> Result<(), ValidationError>` — public free function for arbitrary schema validation.
- 26 tests across 8 test files; full §7.4 gate clean.

### Added — showcase example agents (ADR-021 §7.3 step 6 + §9 Q3/Q5)

- `examples/skill-manifest-ollama-agent/` — primary SKILL.md reference example. LLM-backed `greet` skill. Offline-by-default; live Ollama opt-in via `OLLAMA_BASE_URL` / `RUN_OLLAMA_SMOKE` env vars. `dotenvy` autoload of local `.env` (gitignored); `.env.example` committed with `OLLAMA_BASE_URL=http://localhost:11434` placeholder.
- `examples/agent-role-planner-router-agent/` — deterministic planner + router idiom example (no LLM). Skills `add`, `concat` are manifest-backed.
- `examples/agent-role-critic-agent/` — deterministic critic/evaluator idiom example (no LLM). Skills `validate_against_schema` (uses `turul_a2a_patterns::validate_json`) and `check_invariants` (four invariant kinds) are manifest-backed.
- `examples/post-task-hook-agent/` — `TerminalHook` demonstration. Skills `count`, `metrics` are manifest-backed; the hook is example-level code per ADR-021 §9 Q5.
- Every callable showcase skill is manifest-backed via `SKILL.md`. The role/hook patterns (planner, router, critic, terminal hook) stay code-first because they're orchestration/observation idioms, not skills — each example's README explains why.
- All examples carry novice-focused READMEs (architecture sketch, per-client run commands, expected I/O, troubleshooting, ADR cross-references).

### Added — cross-language interop client matrix (ADR-021 §7.3 step 8)

- `examples/interop-clients/<agent>/<language>/` — 12 client paths (4 agents × 3 languages). Each subdir is a self-contained client crate/script with novice-focused README. No shared abstraction module — duplication is preferred over cleverness for adopter readability.
  - Python: `a2a-sdk==1.0.2` (PyPI). Selects JSON-RPC transport at `/jsonrpc`; sends `SendStreamingMessage` (SSE). Uses `ClientFactory(ClientConfig(...)).create(card)` constructor.
  - Go: `github.com/a2aproject/a2a-go/v2 v2.3.1`. Selects JSON-RPC transport at `/jsonrpc`; sends `SendMessage` (non-streaming). Uses `agentcard.DefaultResolver.Resolve(...)` + `a2aclient.NewFromCard(...)`.
  - Rust: `turul-a2a-client` (in-workspace). Uses REST `/message:send` per the proto's `google.api.http` annotation.
- `examples/interop-clients/CLIENT_MATRIX.md` — agent-rows × language-columns matrix. All 12 cells manually smoke-tested. The framework's `A2aServer` serves both REST and JSON-RPC simultaneously; clients differ only in which surface their SDK selects.

### Added — ADR-022 (Proposed) + ADR-023 (Proposed)

- ADR-022 — Skill-invocation dispatcher profile extension. Specifies the four-point profile contract (declaration via `AgentCapabilities.extensions`, activation via `A2A-Extensions` header, request shape via `Message.metadata`, rejection via `UnsupportedOperationError`). Implementation gated on ADR-022 acceptance.
- ADR-023 — LlmClient abstraction. **Decision (2026-05-23):** the LLM-client abstraction lives in a separate `turul-llm` GitHub repository, not in this workspace. `turul-a2a` stays provider-neutral; examples may optionally consume `turul-llm` crates once that repo ships its first stable releases. Until then, provider calls stay example-local. See ADR-023.

### Internal

- Workspace deps added: `async-trait = "0.1"`, `dotenvy = "0.15"`, `jsonschema = "0.30"`, `serde_yaml = "0.9"`.
- `examples/clients/` (the earlier generic-client layout) removed; replaced by per-agent `examples/interop-clients/<agent>/<language>/` structure.
- ADR-021 amended during implementation to reflect: orphan-rule-safe newtype bridge in examples, `async_trait` adopter ergonomics, reduced-expressivity `securityRequirements` in v1 SKILL.md, explicit "patterns crate ships zero role abstractions; planner/router/critic/post-task-hook are examples only", and the `a2aproject/a2a-go/v2 v2.3.1` Go SDK research result.

## [0.1.20] — 2026-05-21

### Fixed — `BearerMiddleware::with_required_scopes` now enforced at runtime

- `turul-a2a-auth`: `BearerMiddleware` previously accepted required scopes via `with_required_scopes(...)` and advertised them on the `AgentCard` via `SecurityContribution`, but never checked them at request time. The `turul-a2a-auth` README documented a "Required scope missing (Bearer) → 403 / `error="insufficient_scope"`" failure mode that did not exist. Adopters relying on the documented contract were authenticating callers whose tokens did not carry the required scopes.
- Enforcement now runs after JWT validation and principal extraction: every entry in `required_scopes` must appear as an exact SP-delimited token in the OAuth 2.0 `scope` claim, per the RFC 6749 §3.3 ABNF `scope = scope-token *( SP scope-token )`. Tabs and other whitespace are NOT delimiters; substring matches do not count.
- Failure surfaces as `MiddlewareError::HttpChallenge(AuthFailureKind::InsufficientScope)`, which now resolves to **HTTP 403** with a `WWW-Authenticate: Bearer realm="a2a", error="insufficient_scope"` header per RFC 6750 §3. All other `HttpChallenge` kinds continue to resolve to 401. This is the only special case in `MiddlewareError::http_status`.
- Documentation alignment: the `turul-a2a-auth` README's "Reading identity in your executor" example previously referenced `ctx.identity` and `AuthIdentity::Authenticated { .. }`; `ExecutionContext` exposes `owner` and `claims` as direct fields and never had an `identity` field. The example now reads `ctx.owner` and `ctx.claims` directly.

### Fixed — gRPC auth failure wire surface matches HTTP

- The gRPC auth Tower layer was emitting `format!("{err:?}")` into `grpc-message`, which leaked Debug-formatted variant names (`Unauthenticated(InvalidApiKey)`) and — for `MiddlewareError::Internal(String)` — the inner payload itself (e.g. JWKS URLs, validator internals). This reproduced the original ADR-016 motivating regression on the gRPC transport even though the HTTP path had been fixed.
- Both transports now route the wire string through a new `MiddlewareError::wire_body_string()` helper, the single source of truth for the snake_case identifier. `Internal(_)` always collapses to `"internal_error"` on both transports; the inner String is never exposed.
- Status-code mapping addendum: `HttpChallenge(InsufficientScope)` is HTTP 403 (RFC 6750 §3) on the HTTP path and `PERMISSION_DENIED` on gRPC (gRPC has no 403 equivalent under `UNAUTHENTICATED`; `PERMISSION_DENIED` is the closest match, same code used for `Forbidden(_)`).
- New gRPC parity tests pin both `Status::code()` and `Status::message()` for `invalid_api_key`, `invalid_token`, `insufficient_scope`, and `internal_error`, including a regression assertion that `Internal`'s inner String never reaches the wire.

### Added — non-breaking middleware ergonomics

- `RequestContext::from_headers(headers: HeaderMap) -> Self` consolidates the four previously-duplicated struct-literal builders in the HTTP and gRPC auth layers. Adopter middleware that needs to synthesise a context (e.g. for replay, tests) gets a single entry point instead of a five-field literal.
- `MiddlewareStack::empty()` replaces `MiddlewareStack::new(vec![])` boilerplate. Convenience for test harnesses and Lambda adapters wiring `AppState` without auth.
- `PUBLIC_PATHS` / `VERSION_EXEMPT_PATHS` constants in `layer.rs` and `transport.rs` consolidated into one `BYPASS_PATHS` const + `is_bypass_path` helper in `middleware/mod.rs`. Internal refactor; behaviour unchanged.
- Trait and module documentation on `A2aMiddleware` clarified to describe the auth / authorisation / inbound credential forwarding contract. Non-auth interception (metrics, rate-limiting, tracing) should be a separate Tower layer composed outside this trait.

### Known limitation

- The `scp` claim (array form, used by some IdPs including Microsoft Entra) is not consulted. Only the OAuth 2.0 `scope` claim (single space-delimited string) is recognised. Adopters whose IdP emits `scp` instead of `scope` should either configure the IdP to emit `scope`, or layer their own scope check in `AgentExecutor`. A future release may add explicit `scp` support behind an opt-in.

### Compatibility

- Patch release per project versioning rule ("Patch bumps cover compatible runtime changes"). The wire contracts for both scope rejection (HTTP) and gRPC `Status::message()` were already advertised — for HTTP via the documented failure-modes table, for gRPC implicitly via the HTTP parity contract this release makes explicit. Adopters that called `with_required_scopes(...)` without realising it was inert will now see 403 responses for tokens that previously authenticated successfully. Adopters reading `tonic::Status::message()` for assertions will need to update from Debug-formatted strings (`"Unauthenticated(InvalidApiKey)"`) to the canonical snake_case (`"invalid_api_key"`). The added ergonomics methods are additive — no removals or signature changes.

### Deferred to 0.2.0 (no work scheduled)

- `RequestContext::bearer_token` and `RequestContext::extensions` field removal, and `MiddlewareError::Internal(String)` reshape to `Internal(Box<dyn std::error::Error + Send + Sync>)`. See [ADR-020](docs/adr/ADR-020-auth-middleware-contract-cleanup.md) for the full plan, downstream impact survey, and migration guidance. The `A2aMiddleware` trait rename and the `compat-v03` feature-to-runtime promotion are explicitly off the table per the same ADR.

## [0.1.19] — 2026-05-18

### Fixed — publish gate compatible with older clippy

- The 0.1.18 suppression `#[allow(clippy::useless_borrows_in_formatting)]` on the pbjson-generated module raised `unknown_lints` on toolchains where that lint name does not yet exist. Combined with `-D warnings` in the publish gate, this aborted `cargo clippy` before any crate could be packaged.
- Suppression now reads `#[allow(unknown_lints, clippy::useless_borrows_in_formatting)]` so the same source compiles cleanly on both older and newer clippy.
- No runtime, wire, or contract change. Library behavior is identical to 0.1.18.

## [0.1.18] — 2026-05-18

### Added — opt-in least-privilege bootstrap for SQL backends (ADR-019)

- `PostgresConfig` and `SqliteConfig` gain a new field `assume_schema_initialized: bool` (default `false`). When set to `true`, `PostgresA2aStorage::new()` and `SqliteA2aStorage::new()` skip DDL entirely — no `CREATE TABLE`, no `ALTER TABLE`, no `CREATE INDEX`. The runtime then trusts that the operator has provisioned the schema out-of-band (Terraform, sqlx-migrate, hand-rolled SQL).
- Motivation: a deployed agent that uses Postgres should be able to run with `INSERT/UPDATE/DELETE/SELECT` grants on the six `a2a_*` tables only — no `CREATE`/`ALTER` on the schema. Today the framework demands schema-create privilege on every boot, which is more privilege than steady-state operation requires.
- Default is `false`, so existing adopters see zero behavior change. Setting the flag is an explicit transfer of forward-migration responsibility to the operator: future releases that change the schema will document the delta in this CHANGELOG, and adopters running with the flag MUST apply the delta with a higher-privilege role before rolling the new binary.
- DynamoDB is unchanged. `DynamoDbA2aStorage::new()` already does no DDL — tables are provisioned out-of-band, and the runtime IAM principal can omit `dynamodb:CreateTable` / `UpdateTable` / `DeleteTable` today. No flag needed.
- See [ADR-019](docs/adr/ADR-019-least-privilege-storage-bootstrap.md) for the full rationale, including rejected alternatives (separate constructor, transparent detection, default-on) and follow-ups (shipping canonical migration files).

### Schema delta from 0.1.17

None. The schema produced by `create_tables()` is unchanged from 0.1.17. Operators upgrading with `assume_schema_initialized: true` have no migration to apply on this release.

## [0.1.17] — 2026-05-10

### Changed — JSON-RPC `id: null` rejection (small wire tightening)

- Explicit `"id": null` on a JSON-RPC request is now rejected with `-32600 Invalid Request`. The rejection response carries `id: null` per JSON-RPC 2.0 §5.1 (id MUST be Null when the request id cannot be detected/used).
- Notifications continue to be signalled by the **absence** of the `id` key (→ HTTP 204, no body) per §4.1. Only the explicit-null shape is affected.
- First-party clients are unaffected: `turul-a2a-client` does not construct JSON-RPC envelopes (HTTP+JSON / gRPC only), so no client-side guard is required. Third-party callers that previously sent `id: null` must omit the key (notification semantics) or send a string/number id.

### Changed — internal JSON-RPC dispatch via `turul-rpc 0.1`

- The inner non-streaming dispatch table for `/jsonrpc` now routes through `turul-rpc 0.1`. A2A still owns the full outer wire boundary: parse error, envelope validation, `id: null` rejection, notification handling, params-shape validation (`-32602` on array/scalar), `compat-v03` normalization, method-not-found wording (`"Method not found"`, no method name), and streaming.
- `turul-rpc` only sees a `JsonRpcRequest` constructed from already-validated state with a `RequestId` proven to be `String|Number(i64)` and a `RequestParams::Object` — never `Array`. Unknown methods, exotic numeric ids (non-i64), and other edge cases fall back to the legacy direct path so wire bytes are unchanged.
- `impl turul_rpc::r#async::ToJsonRpcError for A2aError` adapts our existing error model (code, message, `google.rpc.ErrorInfo` carried in `data`) onto turul-rpc's error-object trait. The full error envelope shape (including `ErrorInfo`) is unchanged on the wire.

### Added — runtime dependency

- `turul-rpc = "0.1"` (default-features off, `async` feature) added as a runtime dependency of `turul-a2a`. No new crate published, no new public API exposed.

### Unchanged in this release

- **Streaming** (`SendStreamingMessage`, `SubscribeToTask`): SSE wire format and dispatch path are untouched. `turul-rpc::StreamingJsonRpcDispatcher` is not used.
- **Batch**: A2A does not currently advertise a JSON-RPC batch surface; that is unchanged.
- **`compat-v03`**: method/param/response normalization is unchanged.
- **JSON-RPC error envelopes** (success and error response shapes, including `data: google.rpc.ErrorInfo`): byte-identical to 0.1.16 except for the new `id: null` rejection above.
- **All 11 JSON-RPC method names**, HTTP routes, and proto-driven wire shapes: unchanged.

## [0.1.16] — 2026-04-25

### Changed — push-config client API hides proto (breaking)

- **Breaking on the push-config CRUD methods** in both `turul-a2a-client::A2aClient` and `turul-a2a-client::grpc::A2aGrpcClient`:
  - `create_push_config(&task_id, url, token)` — 3-arg ergonomic call replacing the old `(&task_id, pb::TaskPushNotificationConfig)` shape. No proto types in adopter code.
  - `create_push_config_with(&task_id, PushConfig)` — escape hatch for configs that need `authentication`, `tenant`, or other advanced fields.
  - `get_push_config` / `list_push_configs` now return `turul_a2a_types::PushConfig` / `PushConfigPage` instead of the raw proto types. `PushConfigPage` carries `next_page_token: Option<String>` so pagination is preserved.
- **`turul-a2a-types`** gains:
  - `PushConfig` — wrapper over `TaskPushNotificationConfig` with `id()` / `task_id()` / `url()` / `token()` / `authentication()` / `tenant()` accessors and `as_proto()` / `into_proto()` escape hatches.
  - `PushConfigBuilder::new(url, token)` with optional `.task_id(...)` / `.tenant(...)` / `.authentication(PushAuth)` setters.
  - `PushAuth::new(scheme, credentials)` mirroring `AuthenticationInfo`.
  - `PushConfigPage::new(configs, next_page_token)` for paginated list responses.
- Brings push-config into line with `send_message`, `get_task`, etc. — adopter code no longer needs `use turul_a2a_proto as pb` or `..Default::default()` literals.

## [0.1.15] — 2026-04-25

### Added — `MessageBuilder::reference_task_ids` + Life-of-a-Task examples

- **`turul-a2a-client::MessageBuilder::reference_task_ids(I)`** — wires `Message.reference_task_ids` for refinement requests. Required by the new `conversation-agent` example; useful for any adopter implementing the A2A spec's task-refinement flow.

- **`examples/conversation-agent`** (port 3007) — demonstrates task refinement within a single `contextId`. Turn 1: originating task with artifact `sailboat_image.png` + `artifactId=sailboat-v1`. Turn 2: refinement message with `referenceTaskIds=[task1.id]` and same `contextId` → new task (task immutability per spec), same artifact name, new `artifactId=sailboat-v2`. Smoke test asserts `task1.id != task2.id`, `contextId` stable, artifact name reused, `artifactId` differs, v2 body references `task1.id`.

- **`examples/interrupting-agent`** (port 3008) — demonstrates the `INPUT_REQUIRED` interrupted state. Turn 1: pauses the task with a question message; no artifact yet. Turn 2: client sends follow-up with the same `taskId` and `contextId` carrying the answer; executor reads history, completes the task, emits booking artifact. Smoke test asserts `task.id` stable across turns, state transitions `INPUT_REQUIRED → COMPLETED`, artifact contains both the original request and the answer.

- **Lambda example skill declarations** — `lambda-agent` (`lambda-echo`), `lambda-durable-agent` / `lambda-durable-worker` / `lambda-durable-single` (`durable-echo`) now declare a skill on the agent card. Discovery clients see what each agent can do.

- **Per-example verification scripts** under `examples/<name>/scripts/` for the three Lambda examples:
  - `lambda-durable-single/scripts/life-of-a-task.sh` — drives the deployed Function URL through the spec's refinement flow (POST originate → GET → POST refinement → GET), asserts task immutability + `contextId` continuity + both terminals `COMPLETED`. 8 assertions.
  - `lambda-durable-agent/scripts/life-of-a-task.sh` — same flow against the two-Lambda topology.
  - `lambda-agent/scripts/smoke.sh` — single POST + GET against an HTTP-only Lambda.
  - All take `$1` (or `FN_URL` / `A2A_FN_URL` env), exit with the failure count.

### Added — shared pbjson conversion + `Message.metadata` on the client builder

- **`turul-a2a-types::pbjson`** — new module with `json_to_value`, `value_to_json`, `json_object_to_struct`, and `struct_to_json_object` for conversions between `serde_json::Value` and proto `google.protobuf.Value` / `Struct` (re-exported from `turul_a2a_proto::pbjson_types`). Adopters setting `Message.metadata` or `Part.metadata` no longer need to hand-roll the ~20 lines of recursive conversion. Numeric precision note: proto `NumberValue` is `f64`, so `serde_json` integers collapse to floats through the conversion (documented in the module).

- **`turul-a2a-client::MessageBuilder::metadata_json`** + **`metadata`** — new builder methods for populating `Message.metadata`. `metadata_json(HashMap<String, serde_json::Value>)` is the ergonomic form (converts via `pbjson::json_object_to_struct`); `metadata(pbjson_types::Struct)` takes a pre-built proto `Struct`. Calling `metadata_json` with an empty `HashMap` leaves `metadata` as `None` on the wire.

- **Drop-in replacement** for code that previously constructed `SendMessageRequest` by hand to attach `Message.metadata`:
  ```rust
  // Before:
  let base: pb::SendMessageRequest = MessageBuilder::new().data(req).into();
  let mut message = base.message.unwrap();
  message.metadata = Some(my_json_to_pbjson_helper(corrs));
  // ... construct the rest of SendMessageRequest manually
  // After:
  let req = MessageBuilder::new().data(req).metadata_json(corrs).build();
  ```

### Fixed — `handle_http_event_value` emits the matching response shape

`LambdaA2aHandler::handle_http_event_value` previously hardcoded the
response envelope as `ApiGatewayV2httpResponse`. Adopters whose
Lambda sat behind a REST API Gateway (`AWS::ApiGateway::RestApi` with
`AWS_PROXY` integration) received a v2 response shape for a v1
invocation, which API Gateway rejected with `502 Bad Gateway` —
agent-card discovery, `/message:send`, and every other route returned
502 against REST v1 deployments.

The method now detects the inbound shape via
`lambda_http::request::LambdaRequest` and emits the matching
envelope:

| Inbound shape                                       | Response envelope             |
|-----------------------------------------------------|-------------------------------|
| API Gateway v1 (REST) — top-level `httpMethod`/`path` | `ApiGatewayProxyResponse`     |
| API Gateway v2 / Function URL — `requestContext.http` | `ApiGatewayV2httpResponse`    |
| ALB target group — `requestContext.elb`             | `AlbTargetGroupResponse`      |
| WebSocket / unrecognised                             | `Err(...)`                    |

Five new regression tests in
`crates/turul-a2a-aws-lambda/src/lib.rs::handle_http_event_value_shape_tests`
pin the contract: REST v1 in / REST v1 out (the live-fleet 502
regression), v2 in / v2 out, ALB in / ALB out, the wire-distinguishability
of v1 vs v2 envelopes, and the realistic stage-prefixed `/dev/...`
path combined with `strip_path_prefix("/dev")` on the handler — all
emitting v1-shaped responses.

This also corrects the same bug for `LambdaA2aHandler::run_http_and_sqs`,
which dispatches HTTP events through `handle_http_event_value`
internally, and for any adopter composition that calls
`handler.handle_http_event_value(value)` directly. `run_http_only`
was unaffected because it dispatches through `lambda_http::run`,
which has shape-aware response handling of its own.

### Added — HTTP envelope primitive + classifier exposed for composition

Adopters whose single Lambda receives HTTP plus one non-framework
trigger (EventBridge scheduler, DynamoDB stream, custom invoke)
previously had to re-implement the `LambdaRequest` /
`ApiGatewayV2httpResponse` envelope conversion themselves. The
framework now exposes the same primitive it already used internally.

- **`LambdaA2aHandler::handle_http_event_value(value: serde_json::Value) -> Result<serde_json::Value, lambda_runtime::Error>`** — converts a raw Lambda HTTP event `Value` (API Gateway v1/v2 / Function URL / ALB shapes) into a `lambda_http::Request`, dispatches through `Self::handle` (so `strip_path_prefix` is applied), and rebuilds an `ApiGatewayV2httpResponse` `Value`. Text-vs-base64 content-type detection matches the internal dual-event runner. **Not behind the `sqs` feature** — HTTP + EventBridge does not imply SQS.
- **`classify_event` and `LambdaEvent` no longer require the `sqs` feature.** Moved out of `durable.rs` (sqs-gated) into a new `event.rs`. `LambdaEvent::Sqs` is still a variant; the SQS-specific handlers (`handle_sqs`, `run_sqs_only`, `run_http_and_sqs`) remain gated.
- **Removed:** `turul-a2a-aws-lambda::drive_sqs_batch` re-export was lost in the refactor shuffle — restored. `LambdaEvent` and `classify_event` are re-exported from the non-sqs path.
- Docstring for `classify_event` now shows the adopter composition pattern with `handler.handle_http_event_value(value).await` on the HTTP branch (previously said "handled by lambda_http layer" which was wrong).
- 2 unit tests carried over and renamed (`handle_http_event_value_agent_card_returns_text_json`, `handle_http_event_value_rejects_unknown_shape`); 6 new unit tests on `classify_event` in `event.rs` covering API Gateway v1, v2, SQS, EventBridge scheduled, DynamoDB stream, and custom payloads.

### Added — `LambdaA2aServerBuilder::strip_path_prefix`

- **`strip_path_prefix(impl Into<String>)`** on `LambdaA2aServerBuilder`. Rewrites the incoming HTTP request URI — drops a leading path segment before the A2A router sees the request. Needed when Lambda sits behind a REST API Gateway with `AWS_PROXY` integration, which forwards the full stage + resource tree in the path (e.g. a request to `/stage/agent/message:send` hitting a router that expects `/message:send`). The prefix must start with `/` and must not end with `/`; invalid shapes are rejected at `build()` with an error that names the method. Applies to `run_http_only` and `run_http_and_sqs`; SQS events unaffected. Non-matching paths pass through unchanged (router 404s on genuinely unknown paths — the correct failure mode). Segment-boundary aware: `/dev` will not strip `/devs/...`. 13 new tests across the adapter unit tests and the builder integration tests, covering the prefix variants named in A2A spec (`/.well-known/agent-card.json`, `/message:send`, `/tasks/{id}`, `/jsonrpc`, `/extendedAgentCard`).

### Added — Lambda runners hide envelope dispatch from adopters

Adopter `main.rs` no longer reaches for `lambda_http::run`,
`lambda_runtime::run`, `service_fn`, `SqsEvent`, or any AWS
event-envelope type. Pick the runner whose name matches the Lambda's
AWS triggers and `.await?` — the adapter owns the dispatch.

- **`LambdaA2aHandler::run_http_only`** — strict HTTP Lambda (Function URL / APIGW / ALB). Any non-HTTP event errors.
- **`LambdaA2aHandler::run_sqs_only`** *(gated on `sqs`)* — strict SQS consumer. Any non-SQS event errors. Pure consumer Lambdas do **not** need `LambdaA2aServerBuilder::with_sqs_return_immediately(...)` — that wires *enqueueing*, which consumers never do.
- **`LambdaA2aHandler::run_http_and_sqs`** *(gated on `sqs`)* — dual-event Lambda. Classifies each event and routes HTTP → `handle()`, SQS → `handle_sqs()`, anything else → error. Replaces the previous `run_mixed_http_and_sqs` free function (removed, see below).
- **`LambdaA2aHandler::run`** — default entry point. Without `sqs` it aliases `run_http_only`; with `sqs` it aliases `run_http_and_sqs` (handles either shape). Use the explicit runners when you want strict fail-fast on a mis-configured trigger.
- **`LambdaA2aServerBuilder::run`** — fluent shortcut for `self.build()?.run().await`. Builder ends with `.run().await` in `main.rs`; no handler variable needed for the common case.
- Crate-level **"Choosing a runner"** docs in `turul-a2a-aws-lambda/src/lib.rs` with the topology-to-runner matrix.

### Changed (breaking) — runner surface is handler methods, not free functions

- **Removed: `turul-a2a-aws-lambda::run_mixed_http_and_sqs`** (free function, gated on `sqs`). Replaced by `LambdaA2aHandler::run_http_and_sqs` with the same dispatch semantics. Migration: `run_mixed_http_and_sqs(handler).await` → `handler.run_http_and_sqs().await` (or `handler.run().await` for the default).

Unpublished pre-release change — `run_mixed_http_and_sqs` shipped earlier
in this same 0.1.15 commit stack; no `cargo publish` happened between
the introduction and the rename, so no external adopter can have
depended on the free-function shape.

- **`turul-a2a-client::MessageBuilder` configuration-shape methods** — the builder now reaches the `SendMessageRequest.configuration` fields that were previously only accessible by dropping to raw proto literals:
  - `tenant(impl Into<String>)` — request-root tenant.
  - `return_immediately(bool)` — configuration flag.
  - `accepted_output_modes(impl IntoIterator<Item = impl Into<String>>)` — configuration list.
  - `history_length(i32)` / `clear_history_length()` — preserves proto tri-state (None / 0 / n).
  - `inline_push_config(url, token)` — 80%-case inline `TaskPushNotificationConfig`; leaves `task_id` empty for server assignment during atomic registration.
  - `push_config(pb::TaskPushNotificationConfig)` — raw-struct passthrough for adopters who need `authentication` or a pre-minted id.
  - `build()` emits `Some(SendMessageConfiguration)` only when any field is non-default, so callers not touching these methods see no wire change.

- **`turul-a2a-types::Message` wrapper accessors** — `context_id()`, `task_id()`, `metadata()`, `metadata_keys()`. Covers the repeated `msg.as_proto().context_id` / `msg.as_proto().metadata.as_ref().map(...)` patterns without forcing adopters into `as_proto()`. `metadata_keys()` returns a sorted `Vec<String>` of the top-level metadata keys (values intentionally not exposed — adopters who want values reach for `metadata()`).

### Tests

- `crates/turul-a2a/tests/adr018_tests.rs::durable_path_preserves_text_task_id_and_context_id_across_enqueue_dequeue` — automated payload-survival regression. Captures the `QueuedExecutorJob` enqueued by `core_send_message` with `return_immediately=true`, drives `run_queued_executor_job` directly, and asserts the terminal artifact contains the probe text + task id + context id + metadata keys — with a negative assertion that metadata values never leak into the artifact.
- 2 new unit tests for the HTTP envelope helper in `crates/turul-a2a-aws-lambda/src/durable.rs` (agent-card round-trip + unknown-shape rejection).

### Added — earlier on 0.1.14 (examples, not in the release contract)

- `examples/lambda-durable-agent` + `examples/lambda-durable-worker` — ADR-018 production-shape demo (two Lambdas + shared DynamoDB + `examples/lambda-infra/cloudformation.yaml`).
- `examples/lambda-durable-single` — simplest ADR-018 demo (single Lambda, `ReservedConcurrency=1`, in-memory).
- Both verified end-to-end on AWS `ap-southeast-2`; zero ERROR logs on the happy path.

## [0.1.14] — 2026-04-24

### Added — ADR-018 Phase 1 + Phase 2

- **`turul-a2a::durable_executor` module.** `DurableExecutorQueue` trait + `QueuedExecutorJob` payload + `QueueError`. Public extension point for adopters who want framework-managed durable continuation on runtimes that cannot honour `return_immediately=true` with `tokio::spawn` (AWS Lambda).
- **`turul-a2a-aws-lambda` gains `sqs` feature.** Behind the `sqs` feature: `SqsDurableExecutorQueue` (first-party impl, `max_payload_bytes = 256 * 1024`), `LambdaA2aServerBuilder::with_durable_executor(queue)` / `with_sqs_return_immediately(queue_url, client)`, `LambdaA2aHandler::handle_sqs(event)`, `LambdaEvent` + `classify_event` for dual-event routing. `aws-sdk-sqs` is an optional dep behind the `sqs` feature.
- When a durable executor queue is wired, `LambdaA2aServerBuilder::build()` re-enables `RuntimeConfig.supports_return_immediately`. The capability-taking builder shape enforces the "capability, not intent" contract from ADR-017 / ADR-018 — no public boolean setter ships.
- SQS dequeue path commits `TASK_STATE_CANCELED` directly via `atomic_store.update_task_status_with_events` when the ADR-012 cancel marker is set pre-dispatch. The executor is never invoked for queued-then-cancelled tasks, so no side effects leak. `TerminalStateAlreadySet` on a race with a concurrent terminal commit is treated as success.

### Changed — ADR-018 Phase 1

- **`core_send_message` signature change (additive).** Takes a new `claims: Option<serde_json::Value>` parameter before `body`. HTTP and JSON-RPC call sites pass `ctx.identity.claims().cloned()`; gRPC passes `None` until a future ADR wires gRPC auth. `core_send_message` is `#[doc(hidden)]` so this is not a public-API break.
- **Claims now reach executors on the blocking-send path.** `SpawnScope` gains a `claims` field; `ExecutionContext.claims` was previously hardcoded to `None` in `server/spawn.rs` — a pre-existing bug from before ADR-018 where executors silently observed `None` even when the HTTP request presented a valid JWT. Adopter executors that branched on `ctx.claims.is_none()` will observe the fix as an additive behaviour delta.
- **`run_executor_body` extracted as `server::spawn::run_executor_for_existing_task`** (and the SQS consumer entry `run_queued_executor_job`). `spawn_tracked_executor` unchanged externally.
- **Pending-dispatch marker skipped when no push configs exist.** On the atomic-store terminal commit path (all four backends: in-memory, SQLite, Postgres, DynamoDB), the framework now pre-checks whether any push config is registered for the task before writing a `a2a_push_pending_dispatches` marker. Downstream impact: deployments that never register webhooks no longer accumulate marker rows that the recovery workers would scan-and-discard. Configs registered after terminal are not eligible for that terminal event per ADR-009 `registered_after_event_sequence`, so the pre-check is correctness-neutral.

### Documentation

- [ADR-018](https://github.com/aussierobots/turul-a2a/blob/main/docs/adr/ADR-018-lambda-durable-executor-sqs.md) — Lambda durable executor continuation via SQS. Status: Accepted.

### Tests

- 6 new tests in `crates/turul-a2a/tests/adr018_tests.rs` covering envelope round-trip with claims, oversize preflight, successful enqueue leaves `Working` without local executor spawn, enqueue-failure FAILED compensation, blocking-send claims-reach-executor, pending-dispatch-skipped-without-configs.
- 9 new tests in `crates/turul-a2a-aws-lambda/tests/sqs_durable_tests.rs` (gated on `sqs`) covering event classification, terminal idempotent no-op, cancel-marker direct-CANCELED commit without executor, non-terminal executor-runs path, unknown envelope version as batch-item failure, SQS `max_payload_bytes` contract.
- Existing `test_atomic_marker_written_for_terminal_status` parity test updated to register a push config before the terminal commit (otherwise the task-45 fix would skip the marker write).

## [0.1.13] — 2026-04-24

### Changed — `SendMessageConfiguration` honoured on all three transports (ADR-017)

`core_send_message` (shared by HTTP `POST /message:send`, JSON-RPC
`SendMessage`, and gRPC `SendMessage`) now honours three
`SendMessageConfiguration` fields that were previously silently
ignored or silently broken. One of the changes is a breaking behaviour
change on AWS Lambda; the others are additive fixes on all runtimes.

- **Lambda: `return_immediately = true` now returns
  `UnsupportedOperationError`** (HTTP 400 / JSON-RPC -32004 / gRPC
  `INVALID_ARGUMENT`). Previously the flag was silently accepted but
  the background executor had no guarantee of completing in the Lambda
  execution environment (ADR-008, ADR-013 §4.4), leaving tasks stuck
  in `Working` indefinitely with no push callback. If your client sets
  `returnImmediately: true` on Lambda, remove the flag or submit with
  `returnImmediately: false` (blocking send, bounded by the API
  Gateway timeout). Adopters needing fire-and-forget-style work on
  Lambda should invoke their durable mechanism (Step Functions, SQS,
  EventBridge, etc.) from inside their `AgentExecutor::execute` body;
  the A2A task is then Completed for "workflow accepted / started",
  not "workflow finished". See ADR-017 §"Alternatives considered"
  Pattern A. No action required for non-Lambda deployments — the
  existing `return_immediately=true` semantics are preserved.

- **`SendMessageConfiguration.taskPushNotificationConfig` inline push
  configs are now registered atomically with task creation on all
  runtimes.** URL parses up front — malformed URL returns HTTP 400 /
  JSON-RPC -32602 / gRPC `INVALID_ARGUMENT` with zero task persisted.
  If push-storage registration fails after the task was created, the
  task is transitioned to `TASK_STATE_FAILED` with an agent `Message`
  whose `Part::text` reads `inline push notification config
  registration failed: <error>`, and the error is returned to the
  caller; the executor is never spawned. Callers that previously
  worked around the silent drop with a separate
  `CreateTaskPushNotificationConfig` round-trip may remove that
  workaround.

- **`SendMessageConfiguration.historyLength` now trims response
  message history on both `return_immediately=true` and blocking send
  responses, matching `GetTask`.** The three-valued proto semantic is
  preserved exactly (`proto/a2a.proto:150-154`): **unset** means no
  limit (full history returned), **`0`** means empty history, **`n > 0`**
  means the last `n` messages. Callers that relied on receiving the
  full history regardless of the flag must omit `historyLength` —
  setting it to `0` now correctly clears the response history per the
  proto contract.

### Added

- `RuntimeConfig.supports_return_immediately: bool` (default `true`) —
  capability flag consumed by `core_send_message`. The AWS Lambda
  adapter sets this to `false` in `LambdaA2aServerBuilder::build()`.
  The field is `pub` on a `#[non_exhaustive]` struct as an escape
  hatch for tests and advanced internal consumers; it is **not** an
  adopter surface (ADR-017 §"Alternatives considered").

### Test matrix

- 12 new tests in `crates/turul-a2a/tests/adr017_tests.rs` cover
  Lambda gate (HTTP + JSON-RPC), inline push config (HTTP + JSON-RPC
  + invalid URL + missing URL + storage-failure compensation), and
  `historyLength` tri-state (`unset`, `0`, `n=1` on return-immediately
  path, `n=1` on blocking path).

### Documentation

- ADR-017 added under `docs/adr/`.

## [0.1.12] — 2026-04-24

### Changed — wire surface tightening (ADR-016)

Transport auth-failure wire surface is now stable and deliberately
narrower than prior releases. **No public A2A-protocol API changes**;
the changes below affect only the 401/403 responses produced by
`turul-a2a-auth` middleware and by any adopter-supplied middleware
that constructs `MiddlewareError` directly.

- **401/403 JSON body** changed from
  `{"error": {"code": <status>, "message": "<Debug of internal enum>"}}`
  to `{"error": "<kind_string>"}` where `<kind_string>` is one of
  `missing_credential`, `invalid_token`, `invalid_api_key`,
  `empty_principal`, `insufficient_scope`. The previous body text was
  `format!("{err:?}")` of an internal enum — not a stable contract.
  Adopters pattern-matching on the old `message` text need to read the
  `error` string instead.
- **Bearer `WWW-Authenticate`** changed from
  `Bearer realm="a2a", error="invalid_token", error_description="<validator internals>"`
  to `Bearer realm="a2a", error="<rfc6750_code>"`. The `error=` code
  derives from `AuthFailureKind` per RFC 6750 §3 and can only be
  `invalid_request`, `invalid_token`, or `insufficient_scope`.
  `error_description` is omitted intentionally — it previously leaked
  validator internals (JWKS URLs, jsonwebtoken errors, token
  fragments).
- **API-key failures** never emit `WWW-Authenticate` (no canonical
  non-Bearer challenge vocabulary).
- **`RequestContext::Debug`** no longer derives — manual impl redacts
  `bearer_token`, redacts every `headers` value that isn't in a fixed
  safe allowlist (`Content-Type`, `Content-Length`, `Accept`,
  `User-Agent`, `Host`), and prints `extensions` keys only. Header
  names remain visible. Any adopter using `{:?}` to debug auth state
  sees less — read `ctx.bearer_token`, `ctx.identity.owner()`, etc.
  explicitly.
- **`AuthIdentity::Debug`** no longer derives — `Authenticated` variant
  shows `owner` but redacts `claims`.

### Changed — error type shape

- **`MiddlewareError`** variants changed to carry `AuthFailureKind`
  instead of ad-hoc `String` / status + www_authenticate fields:
  - `Unauthenticated(String)` → `Unauthenticated(AuthFailureKind)`
  - `HttpChallenge { status, www_authenticate }` → `HttpChallenge(AuthFailureKind)`
  - `Forbidden(String)` → `Forbidden(AuthFailureKind)`
  - `Internal(String)` unchanged.
- Adopter middleware constructing these variants directly needs
  trivial translation. `matches!(err, MiddlewareError::Unauthenticated(_))`
  patterns keep working.
- `AnyOfMiddleware` no longer concatenates child `WWW-Authenticate`
  values; the highest-precedence selected error's kind drives the
  single emitted header at the transport layer.

### Added

- **`turul_a2a::middleware::AuthFailureKind`** — new public enum,
  `#[non_exhaustive]`. Methods: `body_string()` → stable wire string;
  `bearer_rfc6750_code()` → optional RFC 6750 `error=` code.
- **`turul_a2a::middleware::MiddlewareError::kind()`** → `Option<AuthFailureKind>`.
- **`turul_a2a_auth::RedactedApiKeyLookup`** — first-party `ApiKeyLookup`
  reference implementation with a redacted `Debug` impl that never
  emits key material. Adopters can use it directly or treat it as a
  template for backend-specific lookups.
- **Type-level guard**: compile-fail (via `static_assertions`) that
  `ApiKeyMiddleware`, `BearerMiddleware`, and `StaticApiKeyLookup` do
  not implement `Debug`. Guards against accidental
  `#[derive(Debug)]` leaking credential material.
- **New test suite** `crates/turul-a2a/tests/auth_wire_tests.rs` —
  six E2E assertions on body + header shape for every
  `AuthFailureKind` / variant combination (ADR-016 §4).
- Unit tests covering `AuthFailureKind` mapping, `RequestContext::Debug`
  redaction (bearer token, sensitive headers, allowlist passthrough,
  extensions), and `AuthIdentity::Debug` redaction.

### Migration

For most adopters: no code changes needed. `turul-a2a-auth`'s
`BearerMiddleware` and `ApiKeyMiddleware` continue to work and now
emit the cleaner wire shape automatically.

For adopters who wrote their own `A2aMiddleware` impls:
- Replace `MiddlewareError::Unauthenticated("message")` with
  `MiddlewareError::Unauthenticated(AuthFailureKind::<appropriate>)`.
- Replace `MiddlewareError::HttpChallenge { status, www_authenticate }`
  with `MiddlewareError::HttpChallenge(AuthFailureKind::<appropriate>)`.
- Replace `MiddlewareError::Forbidden("message")` with
  `MiddlewareError::Forbidden(AuthFailureKind::InsufficientScope)`
  (or whatever kind fits).
- `MiddlewareError::Internal(String)` is unchanged.

For adopters parsing 401/403 response bodies: switch from reading
`body.error.code` / `body.error.message` to `body.error` (string).

## [0.1.11] — 2026-04-23

### Changed
- Dependency on `turul-jwt-validator` bumped from `"0.1"` → `"0.2"`.
  The `0.2.0` release of `turul-jwt-validator` is the first version
  published exclusively from its own standalone repository
  ([aussierobots/turul-jwt-validator](https://github.com/aussierobots/turul-jwt-validator));
  the `0.1.x` line on crates.io had originated from the pre-extraction
  embedded copy in this workspace. Runtime behaviour is unchanged —
  the `0.2.0` source is API-identical to `0.1.9`.
- No public API changes in any `turul-a2a*` crate.

## [0.1.10] — 2026-04-23

### Changed
- **`turul-jwt-validator` extracted to its own repository and consumed
  as an external dependency.** The crate now lives at
  [`aussierobots/turul-jwt-validator`](https://github.com/aussierobots/turul-jwt-validator)
  and is pulled from crates.io as `turul-jwt-validator = "0.1"`. Source
  is API-identical to the 0.1.9 embedded copy; the split is structural,
  not behavioural, and enables other Rust projects (including
  `turul-mcp-framework`) to consume the same validator without cloning
  this workspace. No public API changes for `turul-a2a-auth` consumers.
- **Workspace dependency normalization.** All intra-workspace deps
  (`turul-a2a`, `turul-a2a-proto`, `turul-a2a-types`) plus the now-external
  `turul-jwt-validator` are declared once in
  `[workspace.dependencies]` and referenced via `{ workspace = true }`
  in every consuming crate, matching the workspace's existing house rule.

### Removed
- `crates/turul-jwt-validator/` and its workspace-members entry.

No breaking changes — the public API of `turul-a2a-auth` is unchanged,
and `turul-jwt-validator 0.1.9` on crates.io is the same source that
shipped with `turul-a2a 0.1.9`.

## [0.1.9] — 2026-04-22

### Added
- **Skill-level `security_requirements` — declaration-only (ADR-015 — Accepted).**
  Adopters can now publish per-skill security metadata on the
  `AgentCard` via `AgentSkillBuilder::security_requirements(Vec<SecurityRequirement>)`
  and adopter-supplied agent-level metadata via
  `AgentCardBuilder::security_scheme(name, scheme)` /
  `::security_requirement(requirement)`. Post-merge truthfulness
  validation at `A2aServerBuilder::build()` rejects cards whose public
  or no-claims extended card references a scheme not present in the
  merged `security_schemes` map, with per-surface error messages
  (`agent_card` vs. `extended_agent_card`). Runtime skill-level
  enforcement remains deferred — advertising a requirement does NOT
  install a middleware. See `docs/adr/ADR-015-skill-level-security-requirements.md`
  for the full rationale and the normative constraint blocking
  enforcement (no `skill_id` binding on `Message`).
- **New example: `examples/skill-security-agent`.** Two skills on
  one agent, one advertising a bearer requirement, no auth middleware
  installed — demonstrates the declaration-vs-enforcement distinction.

### Internal
- `SecurityAugmentedExecutor::{agent_card, extended_agent_card}`
  refactored to share a single `apply_security_merge` helper with the
  build-time validator so served and validated cards are structurally
  identical.

No breaking changes. Additive API surface; cards that did not set
skill-level or adopter-supplied agent-level security metadata in 0.1.8
continue to build and serve byte-identical output.

## [0.1.8] — 2026-04-22

### Changed
- **`turul-a2a-aws-lambda`: `aws_lambda_events` 0.15 → 1.1** (resolves
  to 1.1.3). 1.0 added `#[non_exhaustive]` to the DynamoDB stream
  types (`Event`, `EventRecord`, `StreamRecord`,
  `DynamoDbEventResponse`, `DynamoDbBatchItemFailure`), so struct
  expressions on those types are no longer legal from downstream
  crates. Internal call sites in `stream_recovery.rs` and its test
  helpers now build through `Default::default()` followed by field
  assignment; two shared helpers (`build_event_record`,
  `event_with_records`) keep the pattern in one place.

  **Breaking for adopters of `turul-a2a-aws-lambda`.** If your
  Lambda handler code passes `aws_lambda_events::dynamodb::Event`
  values to `LambdaStreamRecoveryHandler::handle_stream_event`,
  you must bump your own `aws_lambda_events` dep to `^1.1` — the
  two major versions produce incompatible types.

  Workspace, `examples/lambda-*` crates, and every other publish
  crate are unchanged by this release — only `turul-a2a-aws-lambda`
  has behavioural / ABI impact. Versions bumped across all seven
  publish crates to keep workspace-versioned semantics intact.

## [0.1.7] — 2026-04-22

### Added
- **gRPC transport (ADR-014 — Accepted).** Third thin adapter over
  the shared core handlers (ADR-005 extended). Default builds remain
  HTTP+JSON-only and tonic-free; enabling the new `grpc` feature on
  `turul-a2a-proto`, `turul-a2a`, and `turul-a2a-client` activates a
  tonic 0.14 server and client covering every one of the 11
  `lf.a2a.v1.A2AService` RPCs (9 unary + 2 server-streaming).
  Highlights:
    - `A2aServer::into_tonic_router()` is the single public entry
      point to the gRPC surface; it always composes the same Tower
      auth stack (`A2aMiddleware` / `MiddlewareStack`) as the HTTP
      path, so adopters cannot silently bypass auth. No raw service
      accessor is exposed in 0.1.7.
    - Streaming consumes the ADR-009 durable event store and broker
      (no parallel pipeline). Resume via `a2a-last-event-id` ASCII
      metadata (`{task_id}:{sequence}` — mirrors the SSE
      `Last-Event-ID` convention).
    - `SubscribeToTask` emits the `Task` snapshot as the first event
      on fresh attach (spec §3.1.6). `SendStreamingMessage` does NOT
      emit a synthetic `Task` first — matching the established HTTP
      SSE behaviour; the stream starts at the first persisted
      `StatusUpdate(SUBMITTED)` event.
    - Terminal `SubscribeToTask` surfaces `A2aError::UnsupportedOperation`,
      mapped to `FAILED_PRECONDITION` with
      `ErrorInfo { reason = "UNSUPPORTED_OPERATION", domain = "a2a-protocol.org" }`.
      `PushNotificationNotSupported` and
      `ExtendedAgentCardNotConfigured` map to `UNIMPLEMENTED`
      (capability-absence vs. state-rejection — see ADR-014 §2.5).
    - Tenant precedence (normative, ADR-014 §2.4): the proto
      `tenant` field wins over the `x-tenant-id` metadata when both
      are present. Metadata is a fallback for clients that cannot
      populate the proto field.
    - `last_chunk` is persisted as part of `ArtifactUpdatePayload` in
      the event store (ADR-014 §2.3 two-layer contract) — the gRPC
      adapter reads it back from stored events, never invents it.
- **`grpc-reflection` and `grpc-health` sub-features** on
  `turul-a2a`. Off by default; enable alongside `grpc` to serve
  `grpc.reflection.v1alpha.ServerReflection` or
  `grpc.health.v1.Health`.
- **`turul_a2a_client::grpc::A2aGrpcClient`** (feature-gated): thin
  ergonomic wrapper over the tonic-generated client with the same
  verb surface as `A2aClient` (send/get/list/cancel/stream/subscribe
  + push config CRUD). Exposes `A2aClientError::Grpc` +
  `A2aClientError::grpc_code()` for tonic status inspection.
- **Example: `examples/grpc-agent`** — a two-binary crate
  (`grpc-agent` server + `grpc-client` CLI) demonstrating the full
  flow end-to-end, including `send`, `stream` (chunked artifacts
  with `last_chunk`), `list`, and `get`.
- **Three-transport spec-compliance axis.** `spec_compliance.rs`
  gains a `grpc_parity` module under `--features grpc` proving that
  HTTP+JSON, JSON-RPC, and gRPC emit identical `ErrorInfo` reasons
  and share storage state across transports. 11 new end-to-end
  gRPC integration tests in `crates/turul-a2a/tests/grpc_tests.rs`.

### Notes
- **Not available under `turul-a2a-aws-lambda`.** Lambda lacks
  persistent HTTP/2 (ADR-014 §2.6). Host the gRPC transport on
  ECS / Fargate / AppRunner / Kubernetes / self-managed VMs.
- **TLS is deployer-owned.** A2A v1.0 §7.1 requires TLS 1.2+ in
  production; this framework defers termination to the reverse
  proxy / service mesh (same posture as HTTP).

## [0.1.6] — 2026-04-21

### Fixed
- **DynamoDB cold-start read-after-write race.** A request Lambda on a
  fresh container could write a task via `create_task_with_events`
  and then immediately fail its own follow-up
  `update_task_status_with_events` (the Submitted → Working
  transition) with `TaskNotFound`, because the atomic store's
  internal pre-transaction read used DynamoDB's default
  eventually-consistent `GetItem`. The handler surfaced the error as
  HTTP 404 to the caller even though the task row existed, and the
  executor never ran. Classic symptom: a task stuck in `Submitted`
  state with a ~240 ms Lambda invocation and a 404 response body on
  the first call to a just-warmed container. Fix flips
  `ConsistentRead=true` on three read paths in
  `crates/turul-a2a/src/storage/dynamodb.rs`: `get_task`'s
  `GetItem`, `query_latest_event_sequence`'s `GetItem` (feeds the
  ADR-013 §6.3 monotonic sequence invariant), and
  `query_max_sequence`'s `Query` (picks the next event seq for the
  transact write). Cost: 2× RCU on these specific reads; the right
  trade for A2A's state-machine contract. No changes to other
  backends — SQLite, PostgreSQL and in-memory already satisfy
  read-your-writes by construction.

### Added
- **Read-your-writes requirement is now normative in the storage trait
  docs.** `A2aTaskStorage` grew a top-level "Read-your-writes
  requirement" section spelling out that a read issued after a
  successful write on the same instance MUST observe that write, the
  concrete failure mode when the contract is violated, and which
  backends satisfy it natively vs. which (DynamoDB) require an
  explicit `ConsistentRead=true`. `A2aAtomicStore` grew a companion
  "Read-your-writes across traits" clause making the cross-trait
  visibility guarantee explicit. Future backend authors have a
  durable anchor to point at.
- **Parity test `test_read_your_writes_across_traits`** walks the
  exact four-step send-message sequence
  (`create_task_with_events` → `get_task` →
  `update_task_status_with_events` → `get_task`) and asserts
  visibility at each step. Wired into all four backend test modules
  (in-memory, SQLite, PostgreSQL, DynamoDB). Against DynamoDB-Local
  (synchronous, in-memory) the test cannot empirically reproduce the
  cold-start race, but it documents the contract as executable code
  and will catch any future regression (e.g. an unintended read cache
  in front of `get_task`).
- **Example `README.md` files** for all five examples
  (`echo-agent`, `auth-agent`, `lambda-agent`, `lambda-stream-worker`,
  `lambda-scheduled-worker`) covering purpose, run/deploy steps, and
  how the three Lambda examples compose into an ADR-013 deployment.
  GitHub now renders a README on each example directory.

### Internal
- **Pre-existing clippy cleanups** surfaced by the publish gate:
  `rows.sort_by(|a, b| b.cmp(&a))` in `storage/dynamodb.rs` switched
  to `sort_by_key(|r| Reverse(r))`; unused symmetric encoder
  `claim_status_to_str` in `storage/sqlite.rs` marked
  `#[allow(dead_code)]` with a comment explaining parity with the
  PostgreSQL and DynamoDB analogs.

## [0.1.5] — 2026-04-20

### Fixed
- **`.storage()` no longer auto-wires push delivery (ADR-013 §4.3
  errata).** 0.1.4 required the backend passed to `.storage()` to
  implement `A2aPushDeliveryStore` and automatically assigned it as
  the push delivery store. Because all four first-party backends
  implement every storage trait on the same struct (ADR-009
  same-backend requirement), **any non-push adopter calling
  `.storage(storage)` was silently enrolled into push delivery** and
  forced to call `with_push_dispatch_enabled(true)` to pass the
  §4.3 consistency check — even when they never registered a push
  config.

  This was a conflation of "implements the trait" with "is wired for
  use". Fixed in both `turul_a2a::server::A2aServerBuilder::storage`
  and `turul_a2a_aws_lambda::LambdaA2aServerBuilder::storage`: the
  `A2aPushDeliveryStore` bound is removed, and no auto-assignment
  occurs. Push delivery is now strict opt-in via the existing
  `.push_delivery_store(storage.clone())` setter, which must be
  paired with `with_push_dispatch_enabled(true)` on the storage
  instance (unchanged consistency check).

  **Migration:**
  - Non-push deployments: no changes required. `.storage(storage)`
    works unchanged.
  - Push-using deployments: add `.push_delivery_store(storage.clone())`
    explicitly before `.build()`. This was already the documented
    path; it is now the only path.

## [0.1.4] — 2026-04-20

### Added
- **ADR-013: Lambda push-delivery parity.** Push fan-out now survives the
  request-Lambda returning before deliveries complete. A durable
  `a2a_push_pending_dispatches` marker is written atomically with the
  terminal task/event commit (opt-in via
  `InMemoryA2aStorage::with_push_dispatch_enabled(true)` and per-backend
  equivalents). Two recovery workers in `turul-a2a-aws-lambda`:
  - `LambdaStreamRecoveryHandler` — DynamoDB Streams trigger with
    `BatchItemFailures` partial-batch semantics.
  - `LambdaScheduledRecoveryHandler` — EventBridge Scheduler backstop that
    sweeps stale markers + reclaimable claims with bounded batch limits and
    a structured count summary for CloudWatch alerting.
  Two runnable examples: `examples/lambda-stream-worker` and
  `examples/lambda-scheduled-worker`.
- **Causal no-backfill for push configs** (ADR-013 §4.5 / §6). New column
  `a2a_tasks.latest_event_sequence` (+ `latestEventSequence` attribute on
  DynamoDB) is maintained by every atomic commit. `create_config` stamps
  `registered_after_event_sequence` under a CAS against the read sequence;
  `list_configs_eligible_at_event(seq)` enforces a strict-less-than
  eligibility filter so a config registered concurrently with the terminal
  commit is never retroactively delivered.
- **Server and Lambda builder consistency gates** (ADR-013 §4.3): both
  `A2aServer::builder()` and `LambdaA2aServerBuilder` reject any
  configuration where `push_delivery_store` is wired but
  `push_dispatch_enabled` is false (or vice versa), in either direction.
- **Per-crate license files.** Every publish crate now ships
  `LICENSE-APACHE` and `LICENSE-MIT` inline (symlinks in git; cargo
  package copies the real file content). Previously only the SPDX
  identifier was published.

### Changed
- **Release-scoped compliance wording.** `CLAUDE.md` §169 no longer
  asserts "No known spec compliance gaps remaining" as an absolute claim.
  The new wording scopes compliance to the tested A2A v1.0 HTTP+JSON and
  JSON-RPC server surfaces and names out-of-scope items separately:
  gRPC transport (deferred), deployment-layer TLS 1.2+ / gzip
  (reverse-proxy concern), and deeper per-skill security-scheme
  semantics (agent-level only). Re-verification of
  `proto/a2a.proto` SHA256 against
  `a2aproject/A2A:main/specification/a2a.proto` is now an explicit
  pre-release gate.
- **Upstream proto identity verified.** Vendored
  `crates/turul-a2a-proto/proto/a2a.proto` SHA256
  `4b74c0baa923ae0acb55474e548f1d6e5d3f83b80d757b65f8bf3e99a3c2257f` is
  byte-identical to upstream `a2aproject/A2A:main/specification/a2a.proto`
  as of the 0.1.4 release gate.
- **Workspace fmt sweep** under `rustfmt 1.9.0-stable` (2026-04-14). No
  semantic changes; purely cosmetic line-joining.

### Fixed
- **Package hygiene — tokio dev-dep dedup.** Per-crate dev-dependencies no
  longer redeclare `"full"` on top of the workspace-level base; the
  normalized `Cargo.toml` in every published `.crate` now ships
  `features = ["full", "test-util"]` (previously
  `["full", "full", "test-util"]`). No runtime effect.
- **Cargo-doc workspace build unblocked.** All three Lambda example
  crates declare `[[bin]] name = "bootstrap"` (required by cargo-lambda);
  added `doc = false` to the bin targets so
  `cargo doc --workspace --no-deps` no longer collides on output
  filenames.
- **Three rustdoc broken-link warnings** in `turul-a2a` resolved
  (`EventSinkInner` private-item link, `storage::parity_tests`
  `pub(crate)` link, `PushDispatcher::dispatch` unqualified path).
- **`InMemoryA2aStorage` rustdoc placement** restored after the clippy
  sweep had accidentally re-anchored the backend-level docs to a newly
  extracted type alias.

## [0.1.3] — 2026-04-17

First version published to crates.io.

### Added
- **A2A v0.3 compatibility layer** (opt-in `compat-v03` feature) for `a2a-sdk 0.3.x`
  and Strands Agents SDK clients. Provides JSON-RPC method normalization
  (`message/send` → `SendMessage`), role and task-state enum translation,
  optional `A2A-Version` header, a root `POST /` route, and additive agent card
  fields (`url`, `protocolVersion`, `additionalInterfaces`). Canonical v1.0
  builds remain strict.
- `Message::parse_first_data_or_text` for dual `Data`/`Text` part input parsing
  so wrapper-first executors work with both Turul and `a2a-sdk` clients.
- DynamoDB storage TTL support for tasks, events, and push configs (defaults:
  7 days / 24 hours / 7 days).
- Crate-level `//!` documentation on `turul-a2a` and `turul-a2a-types`.
- Workspace-level `CHANGELOG.md`.

### Changed
- Workspace version bumped from `0.1.2` (pre-publish) to `0.1.3`.
- Proto build enables `ignore_unknown_fields` so v1.0 clients tolerate additive
  v0.3 compat fields in remote agent cards (standard forward-compat behavior).
- All publishable crates now carry `repository`, `homepage`, `readme`,
  `keywords`, `categories`, and `rust-version` via workspace inheritance.
- Internal path-only dependencies (`turul-a2a`, `turul-jwt-validator`) now use
  `version + path` form so they can be published to crates.io.
- `bytes` dependency consolidated to workspace root.
- JWT E2E test switched to `rsa::rand_core::OsRng` to avoid `rand 0.10` /
  `rsa 0.9` version-skew (`rsa` still bridges to `rand_core 0.6`).

## [0.1.2] and earlier — unpublished

Pre-crates.io development. Highlights from the 0.1.x series (not published):

- **ADR-001 – ADR-009** accepted and implemented.
- **D3 durable event coordination** (ADR-009): atomic task + event writes via
  `A2aAtomicStore`; event store is the source of truth and the broker is a
  wake-up signal; terminal replay and `Last-Event-ID` reconnection verified;
  cross-instance streaming proven on shared backends.
- **Four parity-proven storage backends**: in-memory, SQLite, PostgreSQL,
  DynamoDB — all implementing `A2aTaskStorage`, `A2aEventStore`, and
  `A2aAtomicStore`.
- **Auth middleware** (`turul-a2a-auth`): Bearer/JWT via the local
  `turul-jwt-validator` (JWKS caching), and API Key. Transport-layer Tower
  layers with `AuthIdentity` injection (ADR-007).
- **AWS Lambda adapter** (`turul-a2a-aws-lambda`): thin wrapper over the same
  Axum `Router`; request/response only with anti-spoofing for authorizer
  identity (ADR-008).
- **Typed client** (`turul-a2a-client`): wrapper-first request/response types,
  SSE streaming with typed events, push-config CRUD.
- **Dual transport** (ADR-005): HTTP+JSON routes (`/message:send`,
  `/tasks/{id}`, …) and JSON-RPC (`POST /jsonrpc`, all 11 methods) share the
  same core handlers.
- **Spec-aligned error model** (ADR-004): `google.rpc.ErrorInfo` on all A2A
  errors, proto-normative HTTP/JSON-RPC status mapping.
- Proto-first architecture (ADR-001): types generated from normative
  `proto/a2a.proto`, wrapped in ergonomic Rust types with state-machine
  enforcement (ADR-002).

[0.1.6]: https://github.com/aussierobots/turul-a2a/releases/tag/v0.1.6
[0.1.5]: https://github.com/aussierobots/turul-a2a/releases/tag/v0.1.5
[0.1.4]: https://github.com/aussierobots/turul-a2a/releases/tag/v0.1.4
[0.1.3]: https://github.com/aussierobots/turul-a2a/releases/tag/v0.1.3
