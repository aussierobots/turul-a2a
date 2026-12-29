# turul-rt and turul-http Migration (0.3.0) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task by task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move the turul-a2a client and server from Tokio, axum, tower and reqwest onto turul-rt and turul-http, with graceful shutdown and automatic workload classification, as one breaking release.

**Architecture:** Library crates depend on the runtime contract (`turul-rt-core`) and the transport contract (`turul-http`, `turul-sse`); applications choose the backend. The order is: measure the old server, run tests and examples on turul-rt's Tokio backend, move the client, replace its runtime calls, replace its HTTP layer, then move the edges. Every PR leaves the workspace compiling and its tests passing.

**Tech Stack:** Rust 2024, turul-rt, turul-http, turul-sse, rustls with AWS-LC; tonic, sqlx, the AWS SDK and `lambda_runtime` behind features or in their own crates.

**Spec:** [ADR-034](adr/ADR-034-turul-rt-and-turul-http-foundation.md)

## Global Constraints

- One release, 0.3.0. No publishing, tagging or merging without the maintainer's approval.
- MSRV 1.94.1. Every dependency is declared in the workspace root.
- Library crates never depend on the `turul-rt` facade or on a backend, except as dev-dependencies.
- No compatibility layer: each task deletes what it replaces, callers included.
- The wire contract does not change: A2A v1.0.1, the vendored proto, every status code, header and media type.
- Comments, file names, test names and identifiers carry no ADR, phase or task references.
- Commits carry no attribution trailer. `adr-review` runs before each commit that its rule covers.
- Exact revisions of turul-rt and turul-http during development; crates.io versions before release.
- The checks of a PR: tests with SQLite, PostgreSQL and DynamoDB, gRPC tests, wasm client test, RustCrypto auth suite, clippy per storage feature, 1.94.1 check, fmt, docs.
- No build, test or load runs on the shared machine during another project's measured run.

## Review Focus

1. A client that disconnects during a blocking send: the task still ends normally. (Task 7)
2. A reply or a stream event larger than 1 MiB, such as a task snapshot with large artifacts: it arrives whole. (Tasks 5 and 7)
3. A blocking send on an application's own server with the 30 s default request timeout: the caller gets the task, not a 503. (Task 7)
4. A process started on the native backend with a Tokio-only part: a clear error at start-up, no panic on the first request. (Tasks 10 and 11)
5. A send that arrives on an open connection after shutdown began: refused, and nothing is written. (Task 8)

## Increments

| PR | Tasks | Content |
| --- | --- | --- |
| #6 | | Dependency alignment and authentication (open) |
| 2 | | ADR-034 and this plan |
| 3 | 1, 2 | Load harness and Tokio baselines |
| 4 | 3, 4, 5 | Pins, tests on turul-rt's Tokio backend, the client |
| 5 | 6 | Server on turul-rt's primitives |
| 6 | 7, 8, 9 | Server and Lambda adapter on turul-http: routes, streams, shutdown, classification |
| 7 | 10, 11 | Push delivery, authentication, storage, isolation of Tokio |
| 8 | 12, 13 | Examples, documents, comparison on both backends |
| 9 | 14 | Published dependencies and release preparation |

---

### Task 1: Load harness

**Files:**
- Create: `benchmarks/load/{Cargo.toml,Cargo.lock,src/main.rs,src/check.rs}`: a workspace of its own, so its client never changes with ours
- Create: `benchmarks/server/{Cargo.toml,src/main.rs}`: workspace member, `publish = false`
- Create: `benchmarks/run.sh`, `benchmarks/summary.py`, `benchmarks/rates.tsv`, `benchmarks/README.md`
- Modify: root `Cargo.toml` (`members`, `exclude = ["benchmarks/load"]`)

**Interfaces:**
- Produces: `a2a-bench-server`: prints `listening <addr>` and serves an in-memory agent. Text `echo` completes at once with one artifact; `stream` emits 16 artifact chunks and completes; `wait` waits for its cancellation token, then commits CANCELED; `tick` emits an artifact every 10 ms for `subscribe`.
- Produces: `a2a-load ADDR SHAPE RATE SERVER_PID`: offers the shape at a fixed rate on 64 connections, with a status probe at 500 a second on 4 more, for 2 s of warm-up and 8 s measured. Prints one TSV row: latencies of both, rates achieved, errors, the server's CPU and peak memory.
- Shapes: `card`, `get`, `list`, `send`, `send-jsonrpc`, `stream`, `cancel`, `subscribe`.

- [ ] **Step 1:** Write the reply checks as unit tests of `a2a-load`: `a_failed_task_is_an_error`, `a_reply_for_another_task_is_an_error`, `a_stream_with_a_missing_chunk_is_an_error`, `a_stream_without_a_terminal_status_is_an_error`. Each gives the check a hand-written reply and asserts `Err`.
- [ ] **Step 2:** `cargo test --manifest-path benchmarks/load/Cargo.toml`. Expected: FAIL, the checks do not exist.
- [ ] **Step 3:** Implement the checks, the shapes and the server. Every operation's reply is checked; one failed check makes the exit status 1. A latency counts from the moment its request was due. A run with an error, or below 99 in a hundred of its rate, is refused and not averaged. `cancel` times from sending the cancel to its CANCELED reply. `subscribe` holds N streams and times each event from its commit to its arrival.
- [ ] **Step 4:** Run the tests again, then every shape once at a low rate. Expected: PASS, and `errors` is 0 in every row. A rate the server cannot carry exits 1.
- [ ] **Step 5:** Commit: `Load harness for the A2A server`.

### Task 2: Tokio baselines

**Files:** Create `benchmarks/results/tokio-axum.tsv` and `benchmarks/results/tokio-axum.env` (revision, `rustc`, kernel, processor, governor, cores used).

- [ ] **Step 1:** Ask the `turul-rt` session for a quiet slot.
- [ ] **Step 2:** `run.sh` builds the server in release mode, pins server and load to separate physical cores, and starts a fresh server for each row. It offers each shape at two rates, near 40 and 70 in a hundred of the server's four processors or as much as 64 connections carry, ten times in rotated order. It also records the server's CPU time per operation and its peak resident memory.
- [ ] **Step 3:** Measure two servers: the released one, and for `stream` and `subscribe` one whose only change is `TCP_NODELAY` on accepted sockets. Without that option a 16-chunk stream takes 41 ms instead of 0.2 ms, and the migration must not be credited with it.
- [ ] **Step 4:** Check that every row has `errors` 0. Record the spread of the ten runs beside each median. Run `get` with `oha` at the same rate and connections, so figures taken with it elsewhere can be set beside these.
- [ ] **Step 5:** Commit: `Baselines of the axum server on Tokio`.

### Task 3: Development pins

**Files:** Create `ci/turul-rt.rev`, `ci/turul-http.rev`, `scripts/fetch-turul.sh`. Modify `.gitignore`, root `Cargo.toml`, `README.md` (building from source).

**Interfaces:**
- Produces: workspace dependencies `turul-rt-core`, `turul-rt` (`default-features = false`), `turul-rt-tokio`, `turul-rt-native`, `turul-http`, `turul-sse`, each with `path = ".turul/…"` and `version = "0.0.1"`; `exclude` gains `.turul`.

- [ ] **Step 1:** Write `fetch-turul.sh`: for each repository, clone if absent, fetch, check out the revision detached, and fail if the clone has local changes. Running it twice changes nothing.
- [ ] **Step 2:** Run it from a fresh clone of this repository, then `cargo metadata --format-version 1`. Expected: exit 0, and each `.turul/<repo>` is at the revision in its file.
- [ ] **Step 3:** Commit: `Pin turul-rt and turul-http by revision`.

### Task 4: Run the existing server on turul-rt's Tokio backend

**Files:** Modify every `#[tokio::test]` and `#[tokio::main]` in `crates/turul-a2a`, `-auth`, `-aws-lambda`, `-patterns` and `examples/`.

**Interfaces:**
- Produces: tests declared `#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]`, with `start_paused` and `worker_threads` carried over; example mains `#[turul_rt::main(backend = "tokio")]`. `RuntimeHandle::current()` then works in all of them, and Tokio code still runs.

- [ ] **Step 1:** Count the tests: `cargo test --workspace --features sqlite -- --list | grep -c ': test$'`.
- [ ] **Step 2:** Change the attributes with a script; review the paused-clock tests by hand.
- [ ] **Step 3:** Run the full checks. Expected: the same count, all passing, and under a library crate's `src/` only test code changed.
- [ ] **Step 4:** Commit: `Run tests and examples on turul-rt's Tokio backend`.

### Task 5: Client

**Files:**
- Modify: `crates/turul-a2a-client/{Cargo.toml,README.md}`, `src/{lib,sse,error,prelude}.rs`, `tests/{client_tests,wasm}.rs`
- Modify: every caller of `A2aClient::new` and `A2aClient::discover` (`git grep -l 'A2aClient::'`)
- Modify: `docs/adr/ADR-033-client-wasm32.md`

**Interfaces:**
- Consumes: Task 3's dependencies.
- Produces: the client API of ADR-034 section 2. `A2aClientError::{Request(HttpError), Decode(serde_json::Error), Stream(turul_sse::ReadError)}`; `Http`, `A2aError`, `Conversion` and the gRPC variants stay.

- [ ] **Step 1:** Port `client_tests.rs` to the new constructor, run on both backends, and add:
  - `a_reply_larger_than_the_limit_is_an_error`: limit 1,024, body 2,048 bytes, `Request(HttpError::Body(BodyError::TooLarge { limit: 1024 }))`
  - `a_server_that_never_answers_times_out`: timeout 50 ms, `Request(HttpError::Timeout)`
  - `a_body_that_stalls_times_out`: the head arrives, the body does not, same error
  - `a_stream_outlives_the_timeout`: timeout 50 ms, second event after 150 ms, both events arrive
  - `a_two_mebibyte_event_arrives_whole`
  - `an_event_cut_off_by_the_end_of_the_stream_is_not_delivered`
  - `two_clients_share_one_connection_pool`: two clients over one `Arc`, one connection accepted
  - `reserved_characters_in_ids_stay_in_their_segment`: the existing encoding cases
- [ ] **Step 2:** `cargo test -p turul-a2a-client`. Expected: FAIL to compile, no such constructor.
- [ ] **Step 3:** Implement. Build requests with `http::Request` and `url::Url`. Read bodies with `Body::collect(limit)` under what is left of the timeout. Read streams with `EventReader::with_decoder(body, Decoder::with_limit(limit))`. Delete `SseDecoder`, `sse_events` and their unit tests that turul-sse already has.
- [ ] **Step 4:** `cargo test -p turul-a2a-client`; the wasm test against a running `post-task-hook-agent`; `cargo tree -p turul-a2a-client -e normal`. Expected: PASS, and no `reqwest`, `axum` or `tower`.
- [ ] **Step 5:** Update the README recipe (native with HTTPS, browser), ADR-033 and its revision log. Commit: `Client on turul-http`.

### Task 6: Runtime primitives

**Files:** Modify `crates/turul-a2a/src/{executor,event_sink,router}.rs`, `src/server/{mod,spawn,in_flight,liveness}.rs`, `src/streaming/{mod,task_stream}.rs`, `src/push/{dispatcher,delivery}.rs`, `src/storage/in_memory.rs`, `tests/runtime_substrate_tests.rs`; every `AppState` literal and `InFlightHandle::new` call in `crates/turul-a2a-aws-lambda` and the tests; ADR-010, ADR-012, ADR-013, ADR-029.

**Interfaces:**
- Produces: `ExecutionContext::cancellation: turul_rt_core::CancellationToken`
- Produces: `InFlightHandle::new(cancellation, yielded_tx, service: Service)`, which takes a child scope of the server's for the executor; `spawn` starts it there and `abort()` cancels the scope. `set_spawned`, `take_spawned` and the placeholder task are deleted: the supervisor owns the executor's `JoinHandle`. Tokio's channels and locks run on either backend, so they stay until the task that isolates Tokio.
- Produces: `pub struct Service { runtime: RuntimeHandle, scope: ScopeHandle }` in `src/server/service.rs`, a field of `AppState`. The server value and each handler from it share the `TaskScope`, so a handler outlives the server value; the Lambda handler shares its own between its clones. Until Task 7 deletes them, `into_router`, `into_routers` and `into_tonic_router` leave the scope open for as long as the runtime runs, as their background work does today. Every executor, supervisor, cancel commit and loop is spawned on it.
- Produces: `TaskEventBroker::subscribe(&self, task_id) -> TaskEvents` with `async fn changed(&mut self)`, over `event_listener::Event`.

- [ ] **Step 1:** Write `every_serving_path_runs_the_background_loops` (the idle-task sweep still runs for a server that is only a router by now), `aborting_an_executor_leaves_other_executors_running`, and the broker tests that a notification sent before the wait wakes it once. Port the substrate tests to the new handle.
- [ ] **Step 2:** Run them. Expected: FAIL.
- [ ] **Step 3:** Replace the calls. Intervals become loops on `sleep_until`. Each keeps its present missed-tick rule. Lease renewal in particular stays at a fixed rate of `ttl / 3` from the start of a tick, skipping missed ticks; `a_slow_renewal_does_not_stretch_the_period` pins it. All loops start in `build()`.
- [ ] **Step 4:** Run the full checks, then `git grep -nE 'tokio(_util|_stream)?::' crates/turul-a2a/src`. Expected: only `grpc/`, the SQL and DynamoDB stores, and what Task 7 replaces.
- [ ] **Step 5:** Commit: `Server runtime calls on turul-rt-core`.

### Task 7: Handler, routes and streams

**Files:**
- Create: `crates/turul-a2a/src/http/{mod,routes,sse}.rs`; `tests/{routes_tests,custom_route_tests}.rs`
- Modify: `src/{router,jsonrpc,error,profile_dispatch,lib}.rs`, `src/middleware/{layer,transport,mod}.rs`, `src/server/mod.rs`, every caller of `into_router`, `into_routers`, `into_tonic_router`, `build_router`, `bind` and `run`: tests, examples, `src/grpc/mod.rs`
- Modify: `crates/turul-a2a-aws-lambda/{Cargo.toml,README.md}`, `src/{adapter,lib,durable,no_streaming}.rs`; ADR-005, ADR-006, ADR-008, ADR-014

**Interfaces:**
- Produces: `pub enum Operation { SendMessage, SendStreamingMessage, GetTask, ListTasks, CancelTask, SubscribeToTask, CreatePushConfig, GetPushConfig, ListPushConfigs, DeletePushConfig, GetExtendedAgentCard, GetAgentCard }`; Task 9 adds `from_jsonrpc_method`. Until then a JSON-RPC call runs on the server scope as a send does, since its method is known only once the body is read
- Produces: `routes::find(&Method, path: &str) -> Route`, where `Route` is `Matched { operation, tenant, task_id, config_id }`, `JsonRpc`, `MethodNotAllowed { allow }` or `NotFound`; ids are percent-decoded
- Produces: `A2aServer::{handler, serve}`, `A2aServerBuilder::{route, http_config, max_request_bytes}`, `RunningA2aServer::{local_addr, failed}`
- Produces: `A2aServer::grpc_router(&self)`, sharing state with `handler(&self)`
- Produces: `lambda_to_request(lambda_http::Request) -> Result<Request<Body>, Error>` and `response_to_lambda(Response<Body>)`; `LambdaA2aHandler::handle` builds one `RequestContext` per invocation, with the invocation's deadline
- Produces: test helper `common::Oneshot`, `oneshot(Request<Body>)` on any handler

- [ ] **Step 1:** Before changing anything, record what the axum router answers for each method and path of the A2A table, a wrong method on each, an unknown path, encoded and empty ids, a trailing slash, a 2 MiB + 1 body and a body that is not UTF-8: status, `Allow`, `Content-Type` and body. Commit it as `tests/data/route_table.json`, with `routes_tests.rs` asserting it against the axum router.
- [ ] **Step 2:** Point `routes_tests.rs` at `A2aHandler`. Add `a_disconnected_client_does_not_end_its_task`, `a_send_dropped_after_its_first_write_is_still_queued` (drop the handler's future while the store holds that write), `a_blocking_send_answers_before_the_hosts_deadline`, `a_large_event_is_streamed_whole` (2 MiB), and in `custom_route_tests.rs` `a_custom_route_needs_no_version_header_or_credentials`, `a_handler_can_wrap_the_agent`, `build_refuses_a_route_that_cannot_be_served`. Port the Lambda adapter tests, the anti-spoofing ones first, and add `the_invocation_deadline_reaches_the_handler`.
- [ ] **Step 3:** Run them. Expected: FAIL.
- [ ] **Step 4:** Implement in this order: custom route, transport checks, authentication, route, operation. `NoStreamingLayer` becomes a check on `Operation`. The auth and transport tower services become plain functions with the same order and the same answers. From its first write until its executor is registered or its job is queued, a send runs as one task on the server's scope. SSE uses `EventStream` with the event limit at `usize::MAX`, a 15 s keep-alive as now, and the producer on `cx.spawn`. Delete the axum router and its extractors.
- [ ] **Step 5:** Run the full checks. Expected: PASS, `route_table.json` unchanged, and `cargo tree -p turul-a2a -e normal` without `axum` (`tower` still arrives with `reqwest` and `grpc`, `tokio-util` with `tokio-stream`). Any difference from the recorded table is a defect, or is named in the CHANGELOG.
- [ ] **Step 6:** Commit: `Serve A2A as a turul-http handler`.

### Task 8: Graceful shutdown

**Files:** Modify `src/server/{mod,service,in_flight,spawn}.rs`, `src/router.rs`. Create `tests/shutdown_tests.rs`. ADR-004, ADR-010, ADR-012, ADR-014.

**Interfaces:**
- Consumes: `Service`, `InFlightRegistry::wait_empty`, `commit_framework_terminal`.
- Produces: `A2aServerBuilder::shutdown_grace(Duration)`, default 30 s; `RunningA2aServer::shutdown(self)`; `A2aServer::shutdown(self, Duration)`; `Admission::{enter() -> Result<AdmissionGuard, A2aError>, close(), idle()}`, entered before `start_task_turn` on every send path; `A2aError::ShuttingDown` (HTTP 503, JSON-RPC -32603, gRPC UNAVAILABLE).

- [ ] **Step 1:** Write, on a paused clock where time matters: `an_executor_that_finishes_in_the_grace_keeps_its_result`, `an_executor_that_overruns_the_grace_is_failed_with_server_shut_down`, `a_task_waiting_on_the_client_is_left_alone`, `a_send_during_shutdown_writes_nothing`, `a_subscriber_stream_ends_cleanly_at_shutdown`, `a_blocking_send_in_flight_gets_its_answer`, `a_blocking_send_whose_executor_is_aborted_gets_the_failed_task`, `an_executor_that_honours_its_token_ends_canceled`, `an_aborted_executor_has_stopped_before_its_task_is_failed`, `an_executor_that_never_yields_does_not_block_shutdown` (its later write is refused), `a_send_admitted_before_closing_gets_its_executor`, `a_send_that_registers_after_the_grace_does_not_stay_working` (zero grace), `a_grpc_stream_ends_and_health_reports_not_serving`, `shutdown_with_nothing_running_returns_at_once`, `dropping_the_server_commits_nothing`, `a_handler_that_outlives_its_server_refuses_sends`.
- [ ] **Step 2:** Run them. Expected: FAIL.
- [ ] **Step 3:** Implement the six steps of ADR-034 section 7.
- [ ] **Step 4:** Run the tests on both backends. Expected: PASS.
- [ ] **Step 5:** Commit: `Graceful shutdown`.

### Task 9: Classification

**Files:** Modify `src/{executor,router,jsonrpc}.rs`, `src/grpc/service.rs`, `src/http/mod.rs`, `src/server/{mod,spawn}.rs`. Create `tests/classification_tests.rs`.

**Interfaces:**
- Produces: `Operation::task_class(self) -> TaskClass`; `AgentExecutor::task_class(&self, message: &Message) -> Option<TaskClass>`, default `None`; `A2aServerBuilder::executor_class(TaskClass)`.

- [ ] **Step 1:** Write `each_operation_has_the_class_of_the_table` (all twelve), `json_rpc_rest_and_grpc_classify_alike`, `the_executors_answer_wins_over_the_applications`, `build_refuses_control_as_an_executor_class`, and on the native backend with one worker, one compute worker and one control worker, `a_cancel_is_answered_while_the_executors_compute`.
- [ ] **Step 2:** Run them. Expected: FAIL.
- [ ] **Step 3:** Spawn `Control` operations with `cx.task().class(..)` and wait for them. Run `User` operations in the handler's own task. Spawn executors on their scope with their class.
- [ ] **Step 4:** Run the tests, then Task 1's `get` shape with and without the `Control` spawn, and record the difference in the PR.
- [ ] **Step 5:** Commit: `Classify work by operation`.

### Task 10: Push delivery and authentication

**Files:** Modify `src/push/{delivery,ssrf,mod}.rs`, `src/middleware/traits.rs`, `crates/turul-a2a-auth/src/*`, and every caller of `push_delivery_store`: the Lambda builder, `callback-agent` and tests; every caller of `PushDeliveryWorker::new`: the Lambda recovery tests, `lambda-scheduled-worker` and `lambda-stream-worker`; ADR-007, ADR-011.

**Interfaces:**
- Produces: `PushTransport::new(connect: impl Connect, tls: Arc<rustls::ClientConfig>)`; `push_delivery_store(store, transport)`; `PushDeliveryWorker::new` takes the `PushTransport` as a new last argument and otherwise keeps its parameters; `SystemDnsResolver` in place of `TokioDnsResolver`; `A2aMiddleware::check_runtime(&self) -> Result<(), A2aError>`, default `Ok(())`, called by `build()`.

- [ ] **Step 1:** Port the delivery tests. Add `a_name_that_moves_after_validation_is_not_followed`, `two_deliveries_to_one_host_use_two_connections`, `the_certificate_is_checked_against_the_name_and_not_the_address`, `a_failed_handshake_is_not_retried`, `a_redirect_is_not_followed`, `bearer_authentication_on_the_native_backend_is_refused_by_build`.
- [ ] **Step 2:** Run them. Expected: FAIL.
- [ ] **Step 3:** Implement ADR-034 section 8. A handshake failure is an `HttpError::Connect` whose `io::Error` holds a `rustls::Error`, or that happened after the wrapper's own connect succeeded. The wrapper forwards `Connect::runtime`.
- [ ] **Step 4:** Run the tests. Expected: PASS, and `cargo tree -p turul-a2a -e normal` without `reqwest`.
- [ ] **Step 5:** Commit: `Push delivery on turul-http`.

### Task 11: Isolate what needs Tokio

**Files:** Modify `src/storage/{sqlite,postgres,dynamodb}.rs`, `src/grpc/*`, root `Cargo.toml`; ADR-014.

- [ ] **Step 1:** Write `the_sqlite_store_on_the_native_backend_is_refused` and `the_postgres_store_on_the_native_backend_is_refused`: the constructors return an `A2aStorageError` that names the Tokio backend. Expected: FAIL, then implement, then PASS. Both SQL parity suites pass on the Tokio backend.
- [ ] **Step 2:** Write `the_dynamodb_store_on_the_native_backend_is_refused` and `the_grpc_router_on_the_native_backend_is_refused`. Expected: FAIL, then implement, then PASS.
- [ ] **Step 3:** The same for the gRPC client, the SQS queue and the Lambda handler: `the_grpc_client_on_the_native_backend_is_refused`, `the_sqs_queue_on_the_native_backend_is_refused`, `the_lambda_handler_on_the_native_backend_is_refused`.
- [ ] **Step 4:** Make `tokio`, `tokio-util` and `tokio-stream` optional, enabled only by the features that need them. `cargo tree -e normal,features` for `turul-a2a` and `turul-a2a-client` on default features shows no axum, tower, reqwest or tokio-util, and `tokio` with `sync` alone. The gRPC suites pass on the Tokio backend.
- [ ] **Step 5:** Commit: `Isolate the parts that need Tokio`.

### Task 12: Examples and documents

- [ ] **Step 1:** Every example runs on the native backend unless it uses a part of ADR-034 section 9. Add custom routes and signal-driven shutdown to `echo-agent`.
- [ ] **Step 2:** Update `README.md` with a "Moving from 0.2" section (`main`, serving, custom routes, client, push), the crate READMEs, `CLAUDE.md`, `AGENTS.md`, and the CHANGELOG entry for 0.3.0.
- [ ] **Step 3:** Run each example's smoke test and the interop clients. Commit: `Examples and documents for turul-rt and turul-http`.

### Task 13: Comparison

- [ ] **Step 1:** In one quiet slot, run `benchmarks/run.sh` for three servers in rotation: the one from Task 2's revision, the new one on Tokio, the new one on native; for `stream` and `subscribe` also Task 2's `TCP_NODELAY` server. The load binary is the same.
- [ ] **Step 2:** Commit rows and a table of medians with their spread. Say where the new server is slower as plainly as where it is faster.
- [ ] **Step 3:** Delete from the code and manifests anything ADR-034 replaced that is still there, then set it to Accepted.

### Task 14: Release preparation

- [ ] **Step 1:** Once turul-rt and turul-http are on crates.io, use their versions and delete `ci/*.rev` and `scripts/fetch-turul.sh`.
- [ ] **Step 2:** Test an application that uses turul-a2a and turul-mcp-framework together on default features.
- [ ] **Step 3:** Set the CHANGELOG date, run every check and `cargo package` for the seven crates as one set, then ask the maintainer for approval to merge, tag and publish.

## Waiting on others

| Needed | From | Needed for |
| --- | --- | --- |
| A quiet slot on the shared machine | turul-rt | Tasks 2 and 13 |
| crates.io releases | turul-rt, turul-http | Task 14 |
| A turul-http key transport, in a release after 0.4.1 | turul-jwt-validator | Bearer authentication on the native backend. Without it, the refusal of Task 10 ships |
| One shared HTTPS client, or not | turul-http | The recipe in the client README |

