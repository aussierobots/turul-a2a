# ADR-014: gRPC Transport as a Third Thin Adapter

- **Status:** Accepted
- **Date:** 2026-04-21
- **Depends on:** ADR-001 (proto-first architecture), ADR-004 (error model),
  ADR-005 (dual-transport shared-core handlers), ADR-006 (SSE streaming /
  `last_chunk` semantics), ADR-007 (auth middleware), ADR-008 (Lambda
  adapter), ADR-009 (durable event coordination), ADR-010 (executor
  `EventSink`)
- **Spec reference:** A2A v1.0 §1.4 ("the proto is the single authoritative
  normative definition"); `proto/a2a.proto` lines 19-140 (`service A2AService`);
  A2A v1.0 §4 ("Transports") — gRPC binding

## 1. Context

ADR-005 committed the workspace to two wire transports — HTTP+JSON and
JSON-RPC — sharing a single core-handler layer. gRPC was explicitly
deferred. It is item #1 on the Deferred list in `CLAUDE.md` §"Deferred
(ordered by priority)" and is the final-remaining major transport required
to close the A2A v1.0 surface. The normative gRPC service is already present
in the vendored proto (`proto/a2a.proto:19-140`) — 11 RPCs matching one-to-one
to the HTTP and JSON-RPC methods, two of them server-streaming
(`SendStreamingMessage`, `SubscribeToTask`). No protocol design is required;
this ADR decides *how* to expose the already-defined service without
forking the shared-core invariants established by ADR-005, ADR-006, ADR-007,
and ADR-009.

Today:

- `crates/turul-a2a-proto/build.rs` calls `prost_build` + `pbjson_build`.
  `tonic-build` is NOT invoked. No service stubs exist.
- `turul-a2a-aws-lambda` (ADR-008) is request/response + buffered
  `/message:stream` over Lambda Function URLs. It does NOT hold persistent
  HTTP/2 connections.
- `AgentCard.AgentInterface.protocol_binding` already accepts `GRPC`
  (`proto/a2a.proto:340-343`); `AgentCardBuilder::url(..., "GRPC", ...)`
  already works (`crates/turul-a2a/src/card_builder.rs:332`). No schema
  work is needed on the advertisement side.
- Business logic is concentrated in `core_*` functions in
  `crates/turul-a2a/src/router.rs` (ADR-005 §"Decision"). Both HTTP and
  JSON-RPC dispatch through the same functions.
- Streaming is fed from `A2aAtomicStore` + `A2aEventStore` with per-task
  monotonic `event_sequence` (ADR-009 §§1-4); the in-process
  `TaskEventBroker` is a wake-up signal, not a data path (ADR-009 §11).
- Auth is a Tower layer (`A2aMiddleware` stack, ADR-007 §§3-5) with
  `AuthIdentity` extension injection and anti-spoofing rules on
  `X-Authenticated-User` / `X-Authenticated-Tenant`.
- Error handling is an `A2aError` → wire-format mapping (ADR-004 §§3-6)
  with mandatory `google.rpc.ErrorInfo` payload.

This ADR is about adding a third adapter behind these same contracts, NOT
about redesigning any of them. Anything gRPC-specific that doesn't fit
those contracts is an indication the adapter is wrong, not the core.

## 2. Decision

### 2.1 gRPC is a third thin adapter over the shared core

The gRPC surface is implemented as a tonic `A2aService` impl that
translates `tonic::Request<pb::*Request>` ↔ `tonic::Response<pb::*Response>`
by calling the **same** `core_*` functions HTTP and JSON-RPC already
call. gRPC MUST NOT own business logic, validation, state-machine
enforcement, storage interaction, or streaming orchestration. ADR-005's
invariant ("no behavior fork between transports") extends to a third
transport with zero relaxation.

Concretely:

- `SendMessage` / `SendStreamingMessage` / `GetTask` / `ListTasks` /
  `CancelTask` / `SubscribeToTask` / the four push-config RPCs / and
  `GetExtendedAgentCard` all dispatch into existing `core_*` functions.
- Per-RPC request translation extracts the tenant (from
  `pb::*Request.tenant` when present; from `x-tenant-id` metadata
  otherwise; default tenant fallback matches HTTP behaviour).
- Owner is injected by the auth layer via the same `AuthIdentity`
  extension mechanism used by HTTP (ADR-007 §§3-5); the gRPC adapter
  reads it from the request extensions tonic surfaces, not from a
  parallel interceptor stack.

Rationale: a three-way parity obligation (HTTP / JSON-RPC / gRPC) is only
tractable if the core is one. Every divergence adds combinatorial test
burden and creates silent compliance drift. ADR-005's third-transport
touch-point ("add core function, add HTTP route, add JSON-RPC dispatch
case") becomes a four-touch-point list with this ADR: core + HTTP route
+ JSON-RPC case + gRPC RPC case. The core function remains the single
source of truth.

### 2.2 Feature gating and build-pipeline integration (verified)

Verified against the workspace as of 2026-04-21:
`crates/turul-a2a-proto/build.rs` runs `prost_build::Config::new()` +
`pbjson_build::Builder::new()` unconditionally and does NOT invoke
`tonic_build` (the file is 36 lines; no tonic-related code path
exists today). gRPC codegen MUST be additive and MUST NOT change
default-feature behaviour of that build script.

**Locked feature names** (normative — do not rename without amending
this ADR):

- `turul-a2a-proto` feature `grpc`: enables optional build-dependencies
  on tonic 0.14's codegen crates (`tonic-prost-build` and/or
  `tonic-build` per tonic 0.14's split) and emits tonic server + client
  stubs for `lf.a2a.v1.A2AService` in a `grpc` submodule of
  `turul-a2a-proto`, gated by `#[cfg(feature = "grpc")]`.

  The exact `build.rs` mechanism (descriptor sharing with `prost-build`
  vs. two-pass generation vs. an alternative tonic entry point) is
  an implementation decision resolved in the proto-crate commit of
  the implementation plan. Whatever shape `build.rs` takes, the
  following stable invariants MUST hold:

    1. **Default builds unchanged.** Without `--features grpc`,
       `build.rs` MUST produce byte-identical output to today's
       `prost-build` + `pbjson-build` pipeline. `cargo build -p
       turul-a2a-proto` with no features MUST be a no-op observable
       diff relative to 0.1.6.
    2. **Feature-gated at compile time.** HTTP-only adopters MUST
       NOT pay any tonic dependency weight; tonic and its codegen
       crates MUST NOT enter the dependency graph without an explicit
       `--features grpc`.
    3. **Type consistency.** The prost message types, pbjson serde
       impls, and tonic service stubs MUST refer to the same
       underlying proto source and produce a single set of Rust
       types. `pb::SendMessageRequest` as seen by the HTTP/JSON-RPC
       handlers under default features MUST be the identical Rust
       type seen by the tonic-generated service trait under
       `--features grpc` — not a parallel regenerated copy.

- `turul-a2a` feature `grpc` (MUST enable `turul-a2a-proto/grpc`
  transitively): exposes `A2aServer::into_tonic_router()` plus a
  `grpc` module with the service impl. `into_tonic_router()` always
  applies the Tower auth stack per §2.4. `A2aServer::into_routers()`
  is the second public entry point: it returns the HTTP router and
  the gRPC router built over one shared server state (storage, event
  broker, in-flight executor registry), and its gRPC router carries
  the same Tower auth stack as `into_tonic_router()`. These two are
  the only public entry points into the gRPC surface. A raw service
  accessor (e.g. `grpc_service()` returning the un-layered
  `A2aServiceServer`) is deliberately omitted: exposing the
  unauthenticated inner service as a public API would permit
  adopters to compose it into a custom tonic server without the
  Tower layer and silently bypass authentication. If advanced
  composition is required in a later release, the accessor MUST be
  named to make its unauthenticated nature explicit (e.g.
  `unauthenticated_grpc_service()`) and documented accordingly; 0.1.7
  does not ship that path.
- `turul-a2a-client` feature `grpc`: enables a thin tonic-client
  wrapper module (`A2aGrpcClient`). Rationale for the name — symmetric
  with server-side `grpc` on `turul-a2a` and `turul-a2a-proto`,
  because the client crate only re-exports the tonic-generated client
  stub from `turul-a2a-proto` under a thin ergonomic wrapper; it does
  not generate an independent client surface. Single-word `grpc`
  keeps the feature namespace consistent across all three crates
  (see §2.7).

All three features default to **off**. The HTTP+JSON default tree
(`cargo build -p turul-a2a`) MUST NOT add a single tonic crate to
the dependency graph — HTTP-only adopters pay zero weight for gRPC.

**Optional sub-features on `turul-a2a`** (§2.9 is normative; neither
is implied by `grpc` alone):

- `grpc-reflection` (enables `tonic-reflection`): serves
  `grpc.reflection.v1alpha.ServerReflection`. Off by default.
  Enabling `grpc` alone does NOT pull in `tonic-reflection`.
- `grpc-health` (enables `tonic-health`): serves `grpc.health.v1.Health`.
  Off by default. Enabling `grpc` alone does NOT pull in `tonic-health`.

MSRV MUST NOT rise for this change. tonic's current MSRV is compatible
with the workspace `rust-version`; if a future tonic release raises the
floor, that's a separate workspace-level decision — this ADR MUST NOT
pre-raise MSRV for a feature that is off by default.

### 2.3 Streaming — single source of truth

> **Amendment 2026-10-22 — Accepted.** This section replaces the
> 2026-04-21 text. The earlier text ratified two defects: streaming send
> did not open with a `Task` (violating A2A §3.1.2), and it claimed a
> shared replay helper that the code never had (HTTP, JSON-RPC and gRPC
> each carried their own copy of the stream loop). The per-transport
> copies were deleted in the same change that implemented this section.

`SendStreamingMessage` and `SubscribeToTask` on every transport are
produced by **one core stream** in `crates/turul-a2a/src/streaming/`.
Transports encode its items (SSE `data:` frames, JSON-RPC result
envelopes, `pb::StreamResponse`) and do nothing else: no storage reads,
no state checks, no poll interval, no close decision. The durable event
store is the only event source (ADR-009); the broker is a wake-up signal
only.

**Owners.**

| Concern | Single owner |
|---|---|
| Stream items, ordering, close decision, poll interval | `streaming::task_stream::task_event_stream` (one `STORE_POLL_INTERVAL`) |
| Which task a send targets (new vs. continuation) and its validation | `router::resolve_send_target` + `router::start_task_turn`, called by blocking **and** streaming send |
| Opening each streaming RPC | `router::open_send_stream`, `router::open_subscribe_stream`; transports encode only |
| Terminal classification | `turul_a2a_types::state_machine::is_terminal`; stream events decode their status through `TaskStatus` rather than matching wire-name strings |

**Stream contract (normative, A2A v1.0.1).**

1. **First item is a `Task` snapshot** on both RPCs: §3.1.2 ("the
   stream MUST begin with the Task object") and §3.1.6. turul executors
   always produce a Task, so the Message-only stream form of §3.1.2 is
   never emitted.
2. **No duplicate history after the snapshot.** The core reads the
   task's latest event sequence `L`, then the snapshot, then emits
   only events with sequence `> L`. On streaming send, `L` and the
   snapshot are read after `start_task_turn` commits WORKING and
   before the executor is spawned, so `L` is that WORKING event's
   sequence and no overlap is possible. On subscribe, reading `L`
   before the snapshot means an event
   committed in between may appear both in the snapshot and as an
   update. That at-least-once overlap is accepted; the alternative
   (dropping it) loses events. Closing the overlap would need an atomic
   task-plus-sequence read on the storage traits, which is out of scope.
3. **Reconnection.** There is no resume. A client that loses a stream
   reconnects by opening a new `SubscribeToTask`, which, like every
   stream, opens with the snapshot (§3.1.6 L311 has no reconnect
   exception; §3.5.2 L699 defines reconnecting as opening a new
   stream; L762 accepts that a reconnecting client may miss
   intermediate status updates — the snapshot carries the full current
   state). `Last-Event-ID` and `a2a-last-event-id` are ignored, and SSE
   events carry no `id:` field.
4. **Close policy.** The stream closes after emitting a terminal status
   (COMPLETED, FAILED, CANCELED, REJECTED; §3.1.2, §3.1.6 MUST) and
   after emitting INPUT_REQUIRED (§11.7). It stays **open** on
   AUTH_REQUIRED, because §7.6.1 says the agent SHOULD keep active
   response streams open so an out-of-band credential can resume work.
   Where §11.7 ("closes at terminal or interrupted state") conflicts
   with §7.6.1, the more specific SHOULD wins. The same rule applies to
   the snapshot: subscribing to an INPUT_REQUIRED task yields the
   snapshot and then closes.
5. **`last_chunk`** keeps the two-layer contract of ADR-006: not task
   state, but persisted in `ArtifactUpdatePayload` so events read from
   the store preserve chunk boundaries on every transport.
6. **Mid-stream errors.** A storage error after the stream opened ends
   it with one final error item, never silently. The core stream emits
   the `A2aError` and stops; each transport encodes it the way that
   binding reports errors, then closes: HTTP+SSE sends a `data:` frame
   with the AIP-193 error object of an HTTP error response
   (`{"error": {code, status, message, details?}}`,
   `A2aError::to_http_error_body`); JSON-RPC sends a JSON-RPC error
   response carrying the request `id` (`A2aError::to_jsonrpc_error`);
   gRPC ends the stream with the `Status` of §2.5. The specification
   defines no mid-stream error frame; these reuse each binding's own
   error shape so a client's existing error decoding applies.

**Send-target resolution (normative, shared by blocking and streaming send).**

- `message.taskId` empty → new task. Its `contextId` is the message's, or
  freshly generated.
- `message.taskId` set:
  - unknown, or owned by someone else → `TaskNotFound` (§3.1.2);
  - the task is in a terminal state → `UnsupportedOperation` (§3.1.2
    errors list). This replaces today's `InvalidRequest` (-32602, no
    ErrorInfo) on the blocking path;
  - message `contextId` set and different from the task's → rejected
    with `InvalidRequest` (§3.4.3 MUST reject; the spec names no error
    type);
  - message `contextId` empty → inferred from the task (§3.4.3 MUST);
  - the previous turn's executor is still registered on this instance
    (for example parked on AUTH_REQUIRED) → `UnsupportedOperation`,
    checked before any write. Without this, the follow-up committed
    WORKING and then failed to spawn, leaving the task stuck;
  - the task is INPUT_REQUIRED or AUTH_REQUIRED → the message is
    appended and the task moves to WORKING;
  - the task is SUBMITTED or WORKING → `UnsupportedOperation`. The spec
    makes accepting such messages optional (§3.3.3 "MAY"), and turul
    executors only accept follow-ups in an interrupted state, so the
    refusal is an unsupported aspect of the operation — the same error
    as a follow-up arriving while the previous turn's executor runs.
- Terminal `SubscribeToTask` → `UnsupportedOperation` from the core
  (§3.1.6). Transports MUST NOT add their own terminal check; §2.5 maps
  the error to gRPC `FAILED_PRECONDITION`.

**Test obligations.** These are cross-transport tests in
`stream_contract_tests.rs`, each run on HTTP, JSON-RPC and gRPC:

- streaming send: first item is a `Task`;
- a continuation stream on an INPUT_REQUIRED task opens with a `Task`
  and carries no replayed history;
- unknown `taskId` → TaskNotFound; terminal task → UnsupportedOperation;
  contextId mismatch → rejected;
- the stream closes after INPUT_REQUIRED and after terminal states, and
  stays open across AUTH_REQUIRED → WORKING;
- subscribe to a live task emits no event at or below the snapshot
  sequence; a reconnect carrying `Last-Event-ID` /
  `a2a-last-event-id` still opens with the snapshot;
- a follow-up while the previous turn's executor is still running is
  refused before any write;
- a storage error after the snapshot ends the HTTP+SSE stream with the
  AIP-193 error frame and the JSON-RPC stream with an error response
  carrying the request id (`sse_tests.rs`, failing event store);
- the old `sse_tests.rs` assertion that "first event should be
  statusUpdate" is deleted.

The routing test scans the crate's `src/`: only the core stream
defines `STORE_POLL_INTERVAL`, nothing outside it and the storage
backends reads the event store directly, and `jsonrpc.rs` and
`grpc/streaming.rs` open both RPCs through the shared core.

Under ADR-006's single-instance local-broker model, multi-instance gRPC
streaming inherits ADR-009's correctness guarantees (durable store is
truth, broker is wake-up). No new streaming coordination mechanism is
introduced by this ADR.

### 2.4 Auth — same Tower stack, metadata-mapped

Tonic servers compose `tower::Service` layers. The gRPC transport MUST
reuse the existing `A2aMiddleware` stack (ADR-007 §§3-5) as a Tower
layer on the tonic server — not a tonic `Interceptor`, not a parallel
auth pipeline. Specifically:

- The same `A2aAuthLayer` that wraps the axum HTTP router wraps the
  tonic server. Both expose the `AuthIdentity` extension on the inner
  request so the downstream service reads it identically.
- gRPC metadata keys are treated as HTTP headers for auth purposes.
  All auth-relevant metadata is ordinary ASCII metadata (no `-bin`
  suffix): `authorization` (Bearer / API key per `BearerMiddleware`
  / `ApiKeyMiddleware`), `x-tenant-id` (tenant scoping fallback —
  see tenant precedence below), `x-api-key` (alternative key
  carrier). First-party middleware MUST NOT consult binary
  (`-bin`-suffixed) metadata.
- **Tenant precedence (normative).** When a request carries a
  tenant identifier through both the proto `tenant` field on the
  request message and the `x-tenant-id` metadata, the adapter MUST
  use the proto field. The metadata is consulted only when the
  proto field is empty. Rationale: every A2AService request proto
  already carries an explicit `tenant` field (e.g.
  `SendMessageRequest.tenant`, `GetTaskRequest.tenant`, etc.) and
  the proto is the normative wire contract (ADR-001). HTTP binds
  tenant to the URL path (`/{tenant}/...`) and JSON-RPC binds it
  to the `tenant` param — both explicit wire fields; gRPC follows
  the same "explicit wire field wins" rule. `x-tenant-id`
  metadata is kept as a fallback for generic clients that cannot
  set the proto field. A conflict (non-empty proto value +
  different metadata value) is NOT an error but MUST yield a
  defined result: the proto value wins and the metadata is
  ignored. This is tested under §2.11.
- **Protocol version (normative).** Before authentication, the
  gRPC layer validates the `a2a-version` metadata on every
  `A2AService` call (spec Section 3.6.2; Section 10.2 "SHOULD
  validate required service parameters"). The value is compared on
  `Major.Minor` only, by the same `check_version` the HTTP
  transport-compliance layer uses. A missing or empty value means
  0.3 (spec Section 3.6.2), which gRPC never serves — even with the
  `compat-v03` feature, which serves 0.3 on JSON-RPC only — so a
  missing, empty, `0.3` or otherwise unsupported value is rejected
  with `FAILED_PRECONDITION` carrying `ErrorInfo.reason =
  VERSION_NOT_SUPPORTED`. Co-hosted services (`grpc.health.v1`,
  reflection) are not A2A calls and are not checked. The first-party
  `A2aGrpcClient` sends `a2a-version` on every call; generic clients
  such as grpcurl must pass `-H 'a2a-version: 1.0'`.
- ADR-007 §6 anti-spoofing rules apply identically: if a client sends
  `x-authenticated-user` or `x-authenticated-tenant` metadata, the
  middleware MUST strip or reject it before dispatching. The adapter
  MUST NOT trust metadata keys the HTTP layer would not trust.
- `SecurityContribution` propagation into the executor (ADR-007
  §§7-8) uses the same `ExecutionContext` field; the gRPC adapter
  does not add a new pathway.

`AgentCard.security_schemes` remains agent-level (CLAUDE.md §"Deferred"
item 2). Skill-level security is out of scope for this ADR just as for
HTTP and JSON-RPC today.

### 2.5 Error mapping — `A2aError` → `tonic::Status` with `ErrorInfo`

**Normative requirement.** Every gRPC response carrying an A2A error
MUST include a `google.rpc.ErrorInfo` message in `Status.details`
with `reason` set per the table below and `domain = "a2a-protocol.org"`
(the value verified in-tree at `crates/turul-a2a-types/src/wire.rs`
line 83 as `ERROR_DOMAIN`). Reason strings are the exact constants
from `wire::errors::REASON_*`. Tonic's own default status mapping
MUST NOT be relied upon — every `A2aError` variant passes through a
centralised `A2aError` → `tonic::Status` conversion, mirroring the
existing centralised HTTP and JSON-RPC conversions (ADR-004).

The gRPC column is owned by `A2aError::grpc_status` (backed by the
`wire::errors::GRPC_*` constants), per ADR-004, and is asserted with
literal values by the spec-table test in `crates/turul-a2a/src/error.rs`.
`grpc::error::a2a_to_status` only translates that code name into a
`tonic::Code`. The table below restates the owner for reference; where
it and the code disagree, the code and its spec-table test win and this
ADR is corrected. Every row was verified against
`crates/turul-a2a-types/src/wire.rs` (HTTP / JSON-RPC constants and
REASON strings) and `crates/turul-a2a/src/error.rs` (`A2aError`
variants) on 2026-10-22 against the A2A v1.0.1 §5.4 table.

| A2A variant / source                        | HTTP | JSON-RPC | gRPC `Status.code`   | `ErrorInfo.reason`                      |
|---------------------------------------------|------|----------|----------------------|-----------------------------------------|
| `A2aError::TaskNotFound`                    | 404  | -32001   | `NOT_FOUND`          | `TASK_NOT_FOUND`                        |
| `A2aError::TaskNotCancelable`               | 400  | -32002   | `FAILED_PRECONDITION`| `TASK_NOT_CANCELABLE`                   |
| `A2aError::PushNotificationNotSupported`    | 400  | -32003   | `FAILED_PRECONDITION`| `PUSH_NOTIFICATION_NOT_SUPPORTED`       |
| `A2aError::UnsupportedOperation` (state)    | 400  | -32004   | `FAILED_PRECONDITION`| `UNSUPPORTED_OPERATION`                 |
| `A2aError::ContentTypeNotSupported`         | 400  | -32005   | `INVALID_ARGUMENT`   | `CONTENT_TYPE_NOT_SUPPORTED`            |
| `A2aError::InvalidAgentResponse`            | 500  | -32006   | `INTERNAL`           | `INVALID_AGENT_RESPONSE`                |
| `A2aError::ExtendedAgentCardNotConfigured`  | 400  | -32007   | `FAILED_PRECONDITION`| `EXTENDED_AGENT_CARD_NOT_CONFIGURED`    |
| `A2aError::ExtensionSupportRequired`        | 400  | -32008   | `FAILED_PRECONDITION`| `EXTENSION_SUPPORT_REQUIRED`            |
| `A2aError::VersionNotSupported`             | 400  | -32009   | `FAILED_PRECONDITION`| `VERSION_NOT_SUPPORTED`                 |
| `A2aError::InvalidRequest` / deser failure  | 400  | -32602   | `INVALID_ARGUMENT`   | *(no ErrorInfo — non-A2A, per ADR-004)* |
| `A2aError::Internal` (catch-all)            | 500  | -32603   | `INTERNAL`           | *(no ErrorInfo — non-A2A, per ADR-004)* |
| Auth failure (`MiddlewareError`, 401)       | 401  | —        | `UNAUTHENTICATED`    | *(transport auth; not A2aError — ADR-007)* |
| Authz failure (`MiddlewareError`, 403)      | 403  | —        | `PERMISSION_DENIED`  | *(transport auth; not A2aError — ADR-007)* |

Every A2A error except `TaskNotFound`, `ContentTypeNotSupported` and
`InvalidAgentResponse` maps to `FAILED_PRECONDITION`, as the A2A
v1.0.1 table specifies. No A2A error maps to `UNIMPLEMENTED`; clients
distinguish the `FAILED_PRECONDITION` errors by `ErrorInfo.reason`.

Non-A2A errors (`InvalidRequest`, `Internal`) carry no `ErrorInfo`
— this matches ADR-004's decision that framework-level errors are
not protocol-level and do not carry `domain`/`reason`. Transport auth
failures (401/403) are produced by the auth layer before dispatch
(ADR-004 §"Transport auth is NOT modeled in `A2aError`"; ADR-007);
under gRPC they surface from the Tower auth layer as
`tonic::Status::unauthenticated` / `tonic::Status::permission_denied`
with a human-readable message, no `ErrorInfo`.

The A2A v1.0.1 error table (spec Section 5.4) publishes the gRPC
status for every A2A error; `A2aError::grpc_status` follows it
exactly. If the upstream table changes, the owner and its spec-table
test change first and this ADR is amended in the same change.

### 2.6 Lambda — out-of-scope for `turul-a2a-aws-lambda` in the current release

The A2A protocol is **not** gRPC-unfriendly. gRPC-over-HTTP/2 is a
first-class A2A binding and is fully supported by this framework on
any deployment target that provides a persistent HTTP/2 server
endpoint: ECS, Fargate, AppRunner, EKS / vanilla Kubernetes, bare
VMs, on-prem — all supported. The constraint is specific to the AWS
Lambda execution environment:

- AWS Lambda's invocation model is request-scoped. Execution
  environments MAY be frozen indefinitely between invocations
  (ADR-008 §"Context"), and the runtime does not hold a persistent
  HTTP/2 server socket across invocations.
- Tonic servers require long-lived HTTP/2 connections; server-
  streaming RPCs (`SendStreamingMessage`, `SubscribeToTask`) require
  the connection to remain open for the duration of the stream.
- Neither condition is satisfiable under the current Lambda + API
  Gateway / Function URL surface.

Decision for this release:

- `turul-a2a-aws-lambda` MUST NOT expose a gRPC adapter.
- The `grpc` feature on `turul-a2a` MUST NOT be transitively enabled
  by `turul-a2a-aws-lambda`'s default or opt-in features, to
  prevent accidental misconfiguration.
- `AgentCard` advertisement: an operator who deploys via Lambda
  exclusively MUST NOT declare a `GRPC` interface on the card. The
  framework does not enforce this (the card is operator-authored),
  but the ADR-008 Lambda README MUST state it and the card-builder
  docs SHOULD cross-reference this ADR.
- Operators who want gRPC alongside a Lambda surface run a second
  deployment on a persistent host (ECS/Fargate, AppRunner, etc.)
  and advertise both interfaces on the card — this is an adopter
  deployment-architecture concern, not a framework concern.

This mirrors ADR-008 §"Streaming deferred" posture: where the
deployment environment is incompatible with a feature, the adapter
for that environment omits the feature rather than shipping a
half-broken approximation. If a future Lambda runtime surface
offers persistent HTTP/2 (an Envoy / ALB gRPC fronting arrangement
that terminates on non-Lambda compute already works today and is
out-of-scope here), a follow-up ADR evaluates it.

### 2.7 Client story — single crate, opt-in `grpc` feature

A single client crate, `turul-a2a-client`, gains an optional `grpc`
feature (name-locked per §2.2) that enables a `grpc` module exposing
`A2aGrpcClient` — a thin ergonomic wrapper over the tonic-generated
client stub re-exported from `turul-a2a-proto`. The existing
HTTP/JSON-RPC `A2aClient` is unchanged.

Rationale for one crate (vs. spinning `turul-a2a-grpc-client`):

- The A2A spec treats transport as an interchangeable binding, not a
  separate protocol; adopters choose per-interface, not per-SDK.
- `MessageBuilder`, `ClientAuth`, `ListTasksParams`, and the prelude
  produce proto types that tonic-generated clients accept directly.
  Duplicating that surface across two crates is pure carrying cost.
- Release discipline stays simpler (one fewer publish crate, no new
  LICENSE symlink set — see CLAUDE.md §"Release & Publish" item 9).
- The feature name `grpc` is consistent across `turul-a2a-proto`,
  `turul-a2a`, and `turul-a2a-client`. Because `turul-a2a-client`
  does not generate an independent client surface — it re-exports
  the proto's generated tonic client under a wrapper — the symmetric
  single-word `grpc` name is preferable to `grpc-client` (the latter
  would misleadingly imply a separately-generated artifact).

The `grpc` feature on `turul-a2a-client` enables
`turul-a2a-proto/grpc`. Default features stay HTTP-only. Client
discovery (`.well-known/agent-card.json`) reads `AgentCard` and
selects an interface by `protocol_binding`; the client MAY expose
helpers to pick `GRPC` when the `grpc` feature is enabled.

### 2.8 TLS — deployer-owned (same stance as HTTP)

A2A v1.0 §7.1 requires TLS 1.2+ in production. This framework defers
TLS termination to the deployer's reverse proxy / load balancer /
service-mesh sidecar — the same posture as HTTP today (CLAUDE.md
§"Out of scope for the framework release"). The gRPC adapter builds
plaintext `h2c` tonic servers; operators MUST front them with a TLS
terminator (ALB, Envoy, Istio/Linkerd mesh, nginx, etc.). The framework
does NOT ship rustls/openssl bindings as default or opt-in dependencies
on the server crate.

Clients MAY connect with TLS via tonic's standard transport config;
that's an adopter concern in `A2aGrpcClient` construction, not a
framework-imposed policy.

### 2.9 Reflection and health — optional sub-features

- `grpc.reflection.v1alpha.ServerReflection` behind
  `grpc-reflection`. Rationale: grpcurl / Postman / BloomRPC / buf
  CLI all rely on reflection; turning it on is a one-line developer
  quality-of-life win and costs nothing when off. Off-by-default is
  correct because production deployments often disable reflection
  for attack-surface reasons.
- `grpc.health.v1.Health` behind `grpc-health`. Rationale: load
  balancers and service meshes (Envoy, ALB gRPC health checks, k8s
  readiness probes) consume this. The default health status for
  `A2AService` is `SERVING` when the server is accepting requests
  and `NOT_SERVING` during graceful shutdown. Off-by-default so
  adopters can substitute their own health schema if they compose
  multiple services.

Neither sub-feature affects correctness; both are convenience layers
around the same tonic server.

### 2.10 Scope for 0.1.7 (MVP) vs. further-deferred

**In 0.1.7 (gRPC MVP):**

- `tonic-build`-generated server stubs behind `turul-a2a-proto/grpc`.
- All 11 RPCs implemented as adapters over the existing `core_*`
  functions.
- Auth via the existing `A2aMiddleware` Tower stack.
- Streaming (SendStreamingMessage / SubscribeToTask) from the durable
  event store.
- Error mapping per §2.5.
- Spec-compliance suite (`crates/turul-a2a/tests/spec_compliance.rs`)
  extended with a third transport axis under `--features grpc` —
  same assertions, three transports.
- `grpc-reflection` and `grpc-health` sub-features available opt-in.
- Example agent: one of the existing agents gains a `--transport grpc`
  flag; no new example crate (unless reflecting adopter demand during
  implementation review).

**Deferred beyond 0.1.7:**

- gRPC-Web (`tonic-web`). Useful for browsers; no immediate adopter
  demand. Separate ADR if pursued.
- Bidirectional streaming. The A2A proto declares no bidi-stream RPC
  (`proto/a2a.proto:19-140` — streams are all server-streaming); the
  framework MUST NOT invent one.
- xDS / client-side load balancing configuration.
- Skill-level `security_requirements` (already deferred per CLAUDE.md).
- gRPC over Lambda (§2.6 — not a deferral, an explicit non-goal).

### 2.11 Test obligations (normative)

The spec-compliance suite at
`crates/turul-a2a/tests/spec_compliance.rs` extends its transport
axis from `{HTTP+JSON, JSON-RPC}` to `{HTTP+JSON, JSON-RPC, gRPC}`.
gRPC assertions are gated by `--features grpc`; the HTTP and
JSON-RPC axes remain enabled unconditionally.

**Mandatory — RPC coverage.** Under `--features grpc`, all 11 RPCs
MUST be exercised by at least one spec-compliance test case each,
across all three transports:

- 9 unary RPCs: `SendMessage`, `GetTask`, `ListTasks`, `CancelTask`,
  `GetExtendedAgentCard`, `CreateTaskPushNotificationConfig`,
  `GetTaskPushNotificationConfig`,
  `ListTaskPushNotificationConfigs`,
  `DeleteTaskPushNotificationConfig`.
- 2 server-streaming RPCs: `SendStreamingMessage`,
  `SubscribeToTask`.

Exactly the same assertions (state transitions, error codes,
owner/tenant enforcement, push-config CRUD lifecycle,
`SubscribeToTask` first-event == `Task` on fresh attach,
terminal-subscribe rejection, pagination cursor stability,
`ListTasks` ordering — CLAUDE.md §"Spec-aligned behaviors") run on
all three transports. No transport MAY diverge from another on any
of these.

Note on `SendStreamingMessage`: like `SubscribeToTask`, it opens
with the `Task` snapshot on every transport (§2.3), so parity tests
assert a first-Task check on both streaming RPCs.

**Mandatory — stream and send-target parity.** The streaming RPCs'
three-transport assertions live in
`crates/turul-a2a/tests/stream_contract_tests.rs` (the spec-compliance
suite points there). Each runs on HTTP+JSON, JSON-RPC and gRPC and
asserts, with exact per-transport error mapping (A2A §5.4; validation
errors as HTTP 400 / JSON-RPC -32602 / gRPC INVALID_ARGUMENT with no
`ErrorInfo`):
  * the snapshot first, its state, and the exact status sequence after
    it (nothing the snapshot reflects is replayed, including on a
    continuation);
  * the close policy: streams end after terminal states and
    INPUT_REQUIRED and stay open across AUTH_REQUIRED;
  * send-target rules on both blocking and streaming send: unknown
    `taskId` → `TaskNotFound`; terminal task → `UnsupportedOperation`;
    mismatched `contextId` → rejected; absent `contextId` → inferred;
    SUBMITTED / WORKING task → `InvalidRequest`;
  * a follow-up sent while the previous turn's executor is still running
    → `UnsupportedOperation` on every transport, with nothing written;
  * terminal-subscribe → `UnsupportedOperation`, unknown task →
    `TaskNotFound`;
  * artifact chunks: `append` / `lastChunk` on the wire equal what the
    event store holds.

**Mandatory — core-handler sharing is enforced by parity.** ADR-005's
"no behavior fork between transports" invariant (extended by this
ADR to three transports) is a structural test obligation: a bug
introduced in a `core_*` function MUST surface identically on HTTP,
JSON-RPC, and gRPC. If only one transport fails a compliance
assertion, the gRPC adapter (or another adapter) has leaked
business logic and MUST be corrected before merge.

**Mandatory — tenant precedence (§2.4).** The gRPC test suite MUST
include three cases:
  * `proto_tenant_wins_over_metadata`: proto `tenant = "A"` +
    metadata `x-tenant-id: B` → request scopes to tenant `A`.
  * `metadata_fallback_when_proto_empty`: proto `tenant = ""` +
    metadata `x-tenant-id: B` → request scopes to tenant `B`.
  * `empty_when_neither_set`: proto `tenant = ""` + no metadata
    → request scopes to the default tenant (empty string).

- `SendStreamingMessage` (gRPC): the `Task` snapshot first, then
  every event after the snapshot's sequence through to the state
  that closes the stream (§2.3); ordering preserved; every event
  carries the same `(task_id, event_sequence)` it would carry over
  SSE. The durable event store is the source of truth (ADR-009
  §§3-4, §7); the gRPC stream MUST NOT invent its own sequence
  numbers.
- `SubscribeToTask` (gRPC):
  - Attach-to-non-terminal: the `Task` snapshot, then only events
    above its sequence — identical to the SSE equivalent.
  - Reconnection opens with the snapshot like any subscribe;
    `a2a-last-event-id` metadata is ignored.
  - Terminal-subscribe rejection: subscribing to a task in a
    terminal state MUST fail with the A2A
    `UnsupportedOperationError`, surfaced as
    `tonic::Status::failed_precondition` with `ErrorInfo { reason
    = "UNSUPPORTED_OPERATION", domain = "a2a-protocol.org" }`
    per §2.5. The adapter MUST NOT perform its own state check —
    the rejection comes from the shared core.

**Mandatory — same storage backend across all three transports per
parity run.** Each parity run constructs one `A2aServer` with one
storage backend and exercises all three transports against that
single server instance, obtained with `A2aServer::into_routers()` so
the HTTP and gRPC routers also share the event broker and the
in-flight executor registry (two separately built servers would not
see each other's running turns). gRPC tests do not bring their own
storage stack; they share the in-memory default used by the rest of
`spec_compliance.rs`. Per-backend parity (SQLite, PostgreSQL,
DynamoDB) remains the responsibility of ADR-003 / ADR-009 storage
parity tests and is not re-done at the transport layer — but when
those backend-specific tests run the spec-compliance suite, they
MUST run the gRPC axis too.

**Streaming cross-transport observability regression guard.** A
same-tenant / same-task SSE subscriber and gRPC subscriber attached
to the same server MUST agree on event sequence numbers — they
share the event store, so divergence would indicate the gRPC
adapter has acquired a parallel event source (forbidden by §2.3).
This is a regression guard, not a new invariant.

### 2.12 Same-backend / push-delivery invariants unchanged

ADR-009 §8 (event store and task store share the same backend) and
ADR-013 §4.3 (`.storage()` does not auto-wire push delivery;
`.push_delivery_store(...)` is explicit) apply verbatim. Adding gRPC
does not relax either constraint. The `A2aServer::builder()`
consistency checks run identically whether the server is subsequently
served as axum, as tonic, or both.

## 3. Rationale

- **Proto-first stays proto-first (ADR-001).** The gRPC service is
  defined in the proto; this ADR does not re-specify it and cannot
  drift from it. `tonic-build` is another code generator operating
  on the same normative source as `prost-build` and `pbjson-build`.
- **Shared core stays the source of truth (ADR-005).** The marginal
  cost of a third transport is one adapter thin enough to be
  reviewable in a single sitting. Any business logic that sneaks
  into the tonic impl is a bug.
- **Streaming stays correct across instances (ADR-009).** The
  durable event store already solves the cross-instance streaming
  problem for SSE; gRPC inherits that solution by consuming the
  same source.
- **Auth stays Tower-native (ADR-007).** tonic was designed to
  compose with `tower::Layer`; an interceptor-based fork would be
  a self-inflicted wound.
- **Lambda stays supported by NOT supporting gRPC there.** The
  framework's Lambda story is its most complex deployment path;
  adding a half-working gRPC mode would add more surface area than
  value. ADR-008's posture ("don't ship what doesn't fit") applies.
- **Default dependency tree stays HTTP-only.** Feature-gating is
  strict on both the proto crate and the server crate; HTTP-only
  adopters don't pay for gRPC.

## 4. Trade-offs

- **Dependency surface when enabled.** Enabling `grpc` on
  `turul-a2a` pulls in tonic + h2 + http2-stack — ~20 transitive
  crates. Acceptable because it's opt-in; unacceptable if it
  leaked into defaults.
- **Test-matrix growth.** Three-transport parity triples some
  streaming test execution time. Mitigation: gRPC tests run only
  under `--features grpc`; CI runs the matrix on one platform,
  default HTTP-only on the others.
- **`#[non_exhaustive]` on tonic-generated client types.** tonic's
  generated requests and responses are `#[non_exhaustive]` for
  forward compatibility. Adopters constructing these directly must
  use builders or update syntax; this is tonic's standard contract,
  not a framework-introduced constraint.
- **MSRV sensitivity.** tonic releases occasionally raise MSRV.
  Pinning tonic through workspace dependencies contains blast
  radius; an MSRV bump on tonic does NOT automatically bump the
  workspace MSRV as long as the feature is off by default.
- **Reflection and health are tonic-specific.** Enabling either
  sub-feature adds small tonic-side crates (`tonic-reflection`,
  `tonic-health`). Both are standard and well-maintained; no
  alternatives evaluated.
- **Client-side proto-type ergonomics.** gRPC clients work natively
  with raw proto types. `MessageBuilder` already produces proto
  types that tonic accepts, so ergonomic surface is reused; no
  wrapper round-trip needed. If future ergonomic drift shows up
  (e.g. wrapper-only features leaking into HTTP but not gRPC),
  that's a signal to promote the missing helper to the wrapper
  layer, consistent with CLAUDE.md §"Example and API Surface Policy".

## 5. Rejected alternatives

#### 5.1 Separate `turul-a2a-grpc` crate re-implementing handlers

**Rejected.** Violates ADR-005's shared-core invariant and
multiplies the parity-test obligation. A separate crate would
have to either (a) depend on `turul-a2a` for core handlers
(correct, but then the crate boundary is purely organisational
overhead) or (b) re-implement them (bug-for-bug divergence
guaranteed). Neither option adds value; the single-crate
`turul-a2a[grpc]` feature is strictly better.

#### 5.2 tonic `Interceptor` for auth

**Rejected.** tonic interceptors are a parallel abstraction to
Tower layers — they run before the service but don't compose
with the existing `A2aMiddleware` stack. Using them would fork
auth semantics between HTTP and gRPC, violating ADR-007 §§3-5.
tonic supports Tower layers natively; there is no reason to
prefer the narrower interceptor API.

#### 5.3 gRPC events via a dedicated event pipeline

**Rejected.** Duplicates ADR-009 §§3-4 without adding capability.
A parallel stream topology (e.g. gRPC consumes the broker while
SSE consumes the store) would either desynchronise
`event_sequence` or require the broker to carry store data,
both of which ADR-009 §11 explicitly rejects. gRPC reads from
the same durable-store replay path as SSE — no exceptions.

#### 5.4 gRPC over Lambda via API Gateway HTTP/2 proxy

**Rejected as out-of-scope for 0.1.x.** API Gateway's HTTP/2
support does not preserve long-lived server streams in the
Lambda execution model — streams terminate at the adapter
boundary at the latest at Lambda timeout. Attempting a "buffered
gRPC stream" mirror of the buffered SSE path would require
re-serializing streaming RPCs as finite unary responses,
violating the gRPC contract on the wire and surprising standard
gRPC clients (they would see an inexplicable early stream close
with no trailer). If an HTTP/2-capable Lambda target (e.g. API
Gateway v2 with enhanced streaming, or a future Lambda runtime
surface) becomes viable, a follow-up ADR would evaluate it; for
now this is NOT shipped.

#### 5.5 Always-on tonic dependency

**Rejected.** Forces every HTTP-only adopter — including the
Lambda adopter, which cannot use gRPC at all — to pull in
~20 tonic-stack transitive crates. The workspace's
lightweight-by-default posture (ADR-001 rationale) is
incompatible with an unconditional tonic dependency.

#### 5.6 Reflection and health on by default

**Rejected.** Reflection leaks the entire proto surface to any
caller who can reach the port — reasonable for development,
risky as a default for production. Health is schema-coupling:
if the adopter composes `A2AService` alongside their own gRPC
service, the framework's health server would collide with
theirs. Opt-in is the correct posture for both.

## 6. Consequences

**Positive:**

- A2A v1.0's final major transport (gRPC) ships, closing the
  Deferred-list item #1.
- Three-transport parity is structural (one core) rather than
  aspirational — same discipline as ADR-005 two-transport.
- HTTP-only adopters incur zero dependency or binary-size cost.
- Lambda adopters are explicitly and predictably unaffected.
- Streaming correctness carries over from ADR-009 with no
  additional coordination mechanism.
- Auth, error mapping, owner/tenant scoping, state-machine
  enforcement, and push-config CRUD all reuse existing code
  paths — the new surface is bounded.
- Reflection and health are standard gRPC affordances when
  adopters want them, and absent when they don't.

**Negative:**

- Workspace CI grows a matrix axis (`--features grpc`) that
  must be run regularly to catch regressions.
- `turul-a2a-proto` build graph gets a second code-generator
  path; `build.rs` complexity increases. Mitigation: feature-
  gate the tonic-build block; when off, `build.rs` is
  unchanged from today.
- Adopters deploying to both Lambda (no gRPC) and a non-Lambda
  target (gRPC available) must author two `AgentCard`s or omit
  the `GRPC` interface entry from the Lambda advertisement.
  This is a documentation obligation, not a framework one, but
  it is a real adopter friction surface.
- tonic's MSRV trajectory is outside workspace control; if
  tonic ever outpaces the workspace MSRV, the `grpc` feature
  becomes a de facto higher-MSRV opt-in.
- Three rejected-alternatives constraints (no separate crate,
  no interceptor auth, no parallel event pipeline) narrow
  future refactoring options; if any of them later becomes
  desirable, this ADR must be amended before implementation.

## Revision log

- 2026-04-21 — Initial acceptance against A2A v1.0.0.
- 2026-10-22 — Error-mapping table aligned to A2A v1.0.1 §5.4: `PushNotificationNotSupported` and `ExtendedAgentCardNotConfigured` UNIMPLEMENTED→FAILED_PRECONDITION; HTTP column TaskNotCancelable 409→400, ContentTypeNotSupported 415→400, InvalidAgentResponse 502→500, ExtendedAgentCardNotConfigured 404→400 (the 404 row never matched `wire.rs`). The "capability absence → UNIMPLEMENTED" rationale is withdrawn because the spec no longer makes that split.
- 2026-10-22 — §2.3 rewritten and accepted: one core stream for all three transports. Both streaming RPCs open with a `Task` snapshot, with no history replayed after it. Streams close on terminal states and INPUT_REQUIRED and stay open on AUTH_REQUIRED. Send-target resolution is shared by blocking and streaming send, which fixes streaming send ignoring `message.taskId`. Withdraws the earlier rule, in §2.3 and §2.11, that streaming send does not open with a `Task`. Follow-ups are refused while the previous turn's executor is still running; `Last-Event-ID: {task_id}:0` is now a resume; an already-caught-up resumed stream on a closing state ends at once.
- 2026-10-22 — §2.3 item 3: `Last-Event-ID` / `a2a-last-event-id` resume removed and SSE `id:` fields dropped. Resuming without a snapshot broke A2A §3.1.6 L311 (every SubscribeToTask stream MUST open with the Task); reconnecting is a new subscribe (§3.5.2).
- 2026-10-22 — §2.11 test obligations: the one-server rule now names `A2aServer::into_routers()` (shared broker and in-flight registry, not only storage), and a stream and send-target parity list records what `stream_contract_tests.rs` asserts on all three transports — exact §5.4 error mapping, close policy, send-target rules on blocking and streaming send, follow-up refusal while an executor runs, terminal/unknown subscribe, and `append`/`lastChunk` as stored.
- 2026-10-22 — §2.2: `A2aServer::into_routers()` added as a second public gRPC entry point (HTTP and gRPC routers over one shared server state, gRPC side auth-layered exactly as `into_tonic_router()`); the "only public entry point" sentence now names both.
- 2026-10-22 — §2.5: ownership of the gRPC column moved to `A2aError::grpc_status` (`wire::errors::GRPC_*`), per ADR-004; this ADR's table is a restatement, not a second source of truth. The claim that A2A publishes no gRPC table is withdrawn — v1.0.1 §5.4 does. §2.4: the gRPC layer now validates `a2a-version` metadata on `A2AService` calls before auth; missing, empty, `0.3` or unsupported values are rejected with FAILED_PRECONDITION / VERSION_NOT_SUPPORTED regardless of `compat-v03`; health and reflection are exempt.
- 2026-10-22 — §2.3 item 6: a storage error after a stream opened ends it with one error item encoded per binding — HTTP+SSE an AIP-193 `{"error": …}` frame, JSON-RPC an error response with the request id, gRPC a `Status` — instead of closing the SSE streams silently.
- 2026-10-22 — Send-target resolution: a follow-up to a SUBMITTED or WORKING task is `UnsupportedOperation` (was `InvalidRequest`), consistent with the in-flight-executor refusal; accepting such messages is optional in the spec.
- 2026-12-29 — §2.2: the MSRV note refers to the workspace `rust-version` instead of a stale number. No contract change.
- 2026-12-29 — `A2aServer::into_tonic_router` and `into_routers` are replaced by `grpc_router()` and `handler()` over one shared server state. The auth stack on gRPC is unchanged.
- 2026-12-29 — Streams on every transport end when graceful shutdown begins; the subscriber subscribes again elsewhere (ADR-034).
- **2026-12-29** — `A2aServer::grpc_router` returns a `Result`: it is refused without a current Tokio runtime (ADR-034 §9).
