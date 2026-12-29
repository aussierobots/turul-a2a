# ADR-034: turul-rt and turul-http as the Runtime and HTTP Foundation

- **Status:** Accepted on 2026-12-30. The maintainer approved the direction on 2026-12-29, and the paths it replaces are deleted. Costs against the axum server are in [the measurements](../../benchmarks/results/README.md).
- **Date:** 2026-12-29
- **Release:** 0.3.0, client and server together.
- **Changes, each in the slice that changes its code:** ADR-004, ADR-005, ADR-006, ADR-007, ADR-008, ADR-010, ADR-011, ADR-012, ADR-013, ADR-014, ADR-029, ADR-033
- **Plan:** [IMPLEMENTATION-PLAN-0.3.0.md](../IMPLEMENTATION-PLAN-0.3.0.md)

## Context

turul-a2a is written against Tokio, axum, tower and reqwest, and some of them are in its public API:

- `A2aServer::into_router` returns `axum::Router`, so an axum major version is a turul-a2a major version.
- `ExecutionContext::cancellation` is `tokio_util`'s token, `InFlightHandle` takes a Tokio `JoinHandle`, and `A2aClientError::Request` wraps `reqwest::Error`.
- There is no graceful shutdown. `serve` runs until the process ends, and an executor running at that moment leaves its task WORKING.
- The cross-instance cancel poller, the push sweep and retention maintenance run only under `A2aServer::run`. An adopter who serves the router gets none of them.

turul-rt is a runtime contract with a native backend and a Tokio backend. turul-http is an HTTP/1.1 and SSE transport on that contract, with a `Handler` trait for servers and an `HttpClient` trait for clients. turul-mcp-framework is expected to stand on the same two.

## Decision

### 1. Dependencies

Library crates depend on `turul-rt-core`, `turul-http` and `turul-sse`, never on the `turul-rt` facade or on a backend. Applications, examples and tests depend on the facade and choose the backend. Native is the facade's default.

`tokio-util`, `tokio-stream`, `axum`, `tower` and `reqwest` leave the default dependencies of `turul-a2a` and `turul-a2a-client`; `turul-a2a` keeps `tokio` with `sync` and `macros` only (channels and `select!`, neither needs a running runtime). What the contract does not offer comes from crates that need no runtime: `futures` (one-shot channel), `event-listener` (wake-ups), and `std` locks where no lock is held across an await. `hyper` still brings in `tokio` with its `sync` feature alone, which needs no running runtime.

### 2. Client

```rust
A2aClient::new(base_url: impl Into<String>, http: Arc<dyn HttpClient>) -> A2aClient
A2aClient::discover(base_url, http) -> Result<A2aClient, A2aClientError>
    .with_timeout(Option<Duration>)      // default 60 s
    .with_max_response_bytes(usize)      // default 64 MiB
```

- The application supplies the transport: `turul_http::hyper::Client` on native targets, `turul_http::fetch::FetchClient` in a browser or Node. One `Arc` shares a connection pool between clients of several agents. On native targets the calls run inside a turul runtime, on either backend; a plain Tokio runtime is not enough.
- The timeout covers a whole unary call, body included, and a streaming call up to its response head. 60 s is above the server's longest default blocking send (35 s). Before this, there was no limit.
- `turul_sse::EventReader` reads streams. The client's own decoder is deleted. An event cut off by the end of the stream is no longer delivered, as the event-stream format requires; the old decoder delivered it.
- `A2aClientError::Request` wraps `HttpError`. JSON failures become `Decode` and stream failures `Stream`.

turul-http's client follows no redirects, reads no proxy variables and speaks HTTP/1.1 only. reqwest did follow redirects and read proxy variables. An application that needs either implements `HttpClient` over a client that has it.

### 3. Server

The server is a `turul_http::Handler`.

```rust
A2aServer::handler(&self) -> A2aHandler                       // Clone, implements Handler
A2aServer::serve(self, listener: impl Acceptor) -> Result<RunningA2aServer, A2aError>
A2aServer::shutdown(self, grace: Duration)                    // for an application that hosts the handler itself
RunningA2aServer::{local_addr, failed, shutdown}
A2aServer::grpc_router(&self)                                 // feature `grpc`
```

`into_router`, `into_routers`, `into_tonic_router`, `bind`, `run` and `BoundA2aServer` are deleted. The application binds the socket, so it knows the address before serving. Handling signals is the application's.

`build()` needs a current `RuntimeHandle` and fails without one. It starts every background loop, so each way of serving gets all of them. 

**Ownership.** The server value (`A2aServer`, then `RunningA2aServer`) is the only owner of the root `TaskScope`. Handlers and shared state hold a `ScopeHandle`. Dropping the server cancels the scope, so an application that hosts the handler keeps the server for as long as it serves. A handler that outlives its server still answers reads, and refuses sends as during shutdown.

**Limits.** `A2aServerBuilder::http_config` takes turul-http's `Config`. Unset, it is that crate's default with `request_timeout` replaced by the blocking-send time plus its abort grace plus 10 s (45 s with the defaults), because 30 s would answer 503 to a blocking send that is still within its limits. Under an application's own server with an earlier `RequestContext::deadline`, both deadlines of a blocking send move forward to fit before it, and the send ends as any timed-out send does: token tripped, abort grace, terminal task returned. It never returns a WORKING task. A2A request bodies stay limited to 2 MiB, now set by `max_request_bytes` and enforced by the handler; `serve` raises `max_body_bytes` to at least that value, and custom routes have only the latter. An SSE event we encode has no size limit of its own: the first event of a stream is the whole task.

### 4. Routes

One table maps method and path to an `Operation` and its tenant and ids. REST, JSON-RPC and gRPC name their work with the same `Operation`, which is where capability checks and classification look.

Custom routes: `A2aServerBuilder::route(path, impl Handler)`.

- The match is exact and case-sensitive, on the path alone. The handler checks the method.
- `build()` refuses a duplicate, a path that does not start with `/`, and a path the A2A table owns.
- Custom routes match before anything else. No A2A middleware runs for one: no authentication, version check or capability check. This is what a route merged into the axum router got.

Prefixes, wildcards, CORS and other cross-cutting layers are composition: a closure that inspects the request and calls `A2aHandler::handle` is itself a `Handler`.

### 5. Automatic classification

| Work | Class |
| --- | --- |
| Get, list and cancel; subscribe, up to its response head; push configuration; agent cards | `Control` |
| Send and stream, up to handing over to the executor | `User` |
| The executor | `User`, unless overridden |

Nothing has to be configured. An executor's class is the first of `AgentExecutor::task_class(&self, message)` (`None` by default), which can look at the skill; `A2aServerBuilder::executor_class`; and `User`. Only `User` and `Cpu` are accepted: `build()` refuses another application default, and another per-message answer falls back to the default with a warning. An operation cannot be moved out of `Control`.

A class only separates work when the backend has workers for it. The native backend has no control or compute workers unless the application configures them; without them every class shares the same workers. The README and the examples show the setting.

### 6. Executors, cancellation and disconnects

- Each executor runs in a `TaskScope` of its own, a child of the server's scope and never of the request's. A client that disconnects does not end a task.
- The transport drops a handler's future on a disconnect, at `request_timeout` and at the end of the shutdown grace. So everything from a send's first write until its executor is registered or its job is queued runs as one task on the server's scope, and the handler only waits for it. The admission guard of section 7 belongs to that task. Aborting an executor is cancelling its scope.
- The rules of ADR-012 and ADR-029 on who may commit a terminal, and when, are unchanged. The cancel handler's grace wait and commit also run on the server's scope.
- `ExecutionContext::cancellation` is `turul_rt_core::CancellationToken`.

### 7. Graceful shutdown

`shutdown` runs in this order, with a default grace of 30 s (`A2aServerBuilder::shutdown_grace`):

1. Close admission. A send takes an admission guard before its first write and holds it until its executor is registered or its job is queued. After closing, a send gets no guard, writes nothing and is refused: HTTP 503, JSON-RPC -32603, gRPC UNAVAILABLE. At the same moment call turul-http's `Server::shutdown`, which runs alongside steps 2 to 5: it stops accepting, closes idle connections and lets requests in flight finish. A later send on an idle connection to our own listener therefore meets a closed connection; the 503 is for requests already being read and for applications that host the handler. End subscriber streams cleanly on every transport. A client subscribes again elsewhere and gets a fresh snapshot.
2. Wait for the admitted sends, then for the executors in flight, up to the grace.
3. Trip the token of each executor still running and wait `timeout_abort_grace`. One that honours the token commits its own terminal, normally CANCELED. Abort the rest and await their `JoinHandle`s for up to 1 s: an abort takes effect only when the executor next yields, and until then it can still write. An admitted send that registers its executor after the grace has ended gets the same treatment, so step 6 waits until no admission guard is held.
4. Commit FAILED ("server shut down") through `commit_framework_terminal` for each aborted executor whose task is neither terminal nor waiting on the client. This includes an executor that did not yield within that second; the store refuses its later writes because the task is terminal. A `spawn_blocking` job that has started runs on regardless.
5. Wait for the HTTP server to finish writing the answers in flight. It cancels its connections when its own grace ends, so step 1 gives it the shutdown grace plus `timeout_abort_grace` plus 5 s for the aborts, commits and answers.
6. Stop the background loops, then cancel the server's scope. Not before: a task spawned on a cancelled scope never runs, and the commits above run on this scope.

Steps 3 and 4, and the wait for sends still answering, together have `timeout_abort_grace` plus 6 s. A send or a store that does not finish in that time is abandoned and logged, so `shutdown` always returns.

Admission is a gate for shutdown, not a load limit.

An application that serves `grpc_router` shuts its tonic server down itself, after `shutdown` returns. The same holds for a gRPC health service, which the application adds and so reports itself. An application that hosts the handler has no step 5 of ours: `shutdown` instead waits for the sends still running to answer, before it cancels the scope. A push delivery cut off here leaves its pending marker, and the reclaim sweep of the next instance picks it up. Dropping the server without `shutdown` aborts its executors and commits nothing.

### 8. Push delivery keeps its address check

The SSRF rule stands: resolve once, validate every address, connect only to a validated address. A private `Connect` wrapper ignores the host it is given and dials the validated address, inside `TlsConnector`, so the certificate name and the `Host` header still come from the URL. Each attempt has its own client that keeps no idle connection: a pooled one could carry a later delivery to an address validated earlier. Redirects are not followed. Names are resolved with `to_socket_addrs` on the runtime's blocking threads.

The application supplies the outbound connector and TLS configuration in a `PushTransport`, given to `push_delivery_store` together with the store.

### 9. What still needs Tokio

| Part | Why | Isolated by | Alternative |
| --- | --- | --- | --- |
| gRPC server and client | tonic, over hyper's HTTP/2 | feature `grpc` | None: turul-http has no HTTP/2 |
| DynamoDB storage; SQS queue | The AWS SDK's default HTTP client and timer | features `dynamodb`, `sqs` | The SDK accepts another HTTP client and sleeper. An adapter over `HttpClient` is possible; not in 0.3.0 |
| SQLite and PostgreSQL storage | sqlx is built with its Tokio runtime | features `sqlite`, `postgres` | sqlx also has a smol runtime, which could lift this later. Not in 0.3.0 |
| Lambda | `lambda_runtime` | crate `turul-a2a-aws-lambda` | None |
| Bearer authentication | turul-jwt-validator 0.4 fetches keys with reqwest and Tokio's timer, and panics without Tokio | crate `turul-a2a-auth` | A turul-http transport, owned by that project and planned for a later release. Until then the native backend is refused |

Each of these checks for a Tokio context when it is constructed, or in `build()`, and returns an error that names the part and the backend to select. None may panic on the first request. The SQS queue takes a ready-made client, so it is checked at `enqueue`.

### 10. Development pins

turul-rt and turul-http are not on crates.io, and their repositories use SHA-256 objects, which Cargo cannot fetch. `ci/turul-rt.rev` and `ci/turul-http.rev` hold the exact revisions. `scripts/fetch-turul.sh` clones both at those revisions into `.turul/`, which git ignores, and the workspace depends on them by path. Before 0.3.0 is published these become crates.io versions, and the script and revision files are deleted.

## Alternatives considered

- **Keep axum behind an adapter.** Two HTTP stacks, and axum stays in the public API.
- **Offer both the axum router and the handler for a release.** A compatibility layer for a framework still in development.
- **Let the client build its own transport.** It would tie the library to a backend and a certificate store. If turul-http comes to own a default HTTPS client, the README points to it.
- **A router of our own with patterns and layers.** Composition of handlers already covers it.

## Consequences

- An adopter's `main`, server start-up, client construction and custom routes change. The README has a migration section.
- Tasks no longer stay WORKING after an orderly restart.
- One request costs one more spawn when its operation is `Control`. The benchmarks decide whether that is acceptable.
- turul-a2a takes on two unreleased dependencies and cannot be published before them.

## Required tests

1. The stream contract, spec compliance, capability and cancellation suites pass on the native and the Tokio backend.
2. A client that disconnects during a blocking send does not end the task, and one that disconnects between the first write and the start of the executor does not leave it WORKING.
3. Each step of shutdown: an executor that finishes inside the grace keeps its result; one that honours its token ends CANCELED; one that does neither is FAILED, and its blocking sender receives that task; an INPUT_REQUIRED task is untouched; a send during shutdown writes nothing; a subscriber's stream ends without an error.
4. A push delivery whose host name resolves to another address after validation connects only to the validated one, and two deliveries to one host never share a connection.
5. A custom route is reached without credentials on a server that requires them, and `build()` refuses a duplicate and an A2A path.
6. Cancel and get are answered while every worker is occupied by `Cpu` executors (native backend with control workers).
7. Every part in section 9 returns its error, and does not panic, on the native backend.
8. No default dependency of `turul-a2a` or `turul-a2a-client` is axum, tower, reqwest, tokio-util, or tokio with a feature beyond `sync` and `macros`.

## Revision log

- 2026-12-29: Proposed.
- 2026-12-29: SQLite and PostgreSQL storage stay on Tokio in 0.3.0 and are refused on the native backend; the trial of sqlx on smol is dropped.
- 2026-12-29: A JSON-RPC body is read for its method before dispatch, to choose the class. gRPC runs only on the Tokio backend, which has no classes, so it spawns nothing for them. `Control` work, and the cancel commit and abort timer behind it, run on the server's scope, so a cancel finishes when its client goes away.
- 2026-12-29: Default builds keep `tokio` with `sync` and `macros` (the latter for `select!`). Tokio-only parts are refused by asking for a current Tokio runtime, which is what they need. The SQS queue takes a ready-made client and is checked at `enqueue`.
- 2026-12-30: `run`, `bind` and `BoundA2aServer` are gone from the code. Examples run on the native backend; besides those that use section 9, `skill-manifest-ollama-agent` stays on Tokio because its model client needs it. Signal handling in `echo-agent` uses the `ctrlc` crate.
- 2026-12-30: Accepted. Against the axum server, the Tokio backend costs about the same processor time per operation (12% more for `subscribe`); the native backend costs 12% to 37% more, with a much shorter tail for reads at moderate load.
