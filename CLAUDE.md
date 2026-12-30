# CLAUDE.md

1. Don’t assume. Don’t hide confusion. Surface tradeoffs.
2. Minimum code that solves the problem. Nothing speculative.
3. Touch only what you must. Clean up only your own mess.
4. Define success criteria. Loop until verified.

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Turul-a2a is a Rust implementation of the A2A (Agent-to-Agent) Protocol v1.0. Licensed under MIT OR Apache-2.0.

**Proto-first architecture**: Types are generated from the normative `proto/a2a.proto` (package `lf.a2a.v1`) using `prost` + `pbjson`, then wrapped in ergonomic Rust types.

**Current release**: see `CHANGELOG.md` for the version-by-version contract.

## Build & Development Commands

```bash
scripts/fetch-turul.sh                     # Once per checkout and after a pin in ci/*.rev changes: turul-rt and turul-http into .turul/
cargo build --workspace                    # Build all crates
cargo check --workspace                    # Type-check
cargo test --workspace                     # Run all tests
cargo test --workspace --features sqlite   # Include SQLite parity tests
cargo clippy --workspace -- -D warnings    # Lint (deny warnings)
cargo fmt --all -- --check                 # Format check

# Per-crate tests
cargo test -p turul-a2a-proto              # Proto generation + wire format
cargo test -p turul-a2a-types              # Types, state machine, wrappers
cargo test -p turul-a2a                    # Server, storage, handlers, auth, E2E
cargo test -p turul-a2a-auth               # Auth middleware (API key, Bearer)
cargo test -p turul-a2a-auth --no-default-features --features rust_crypto   # same suite on the RustCrypto backend; never test this crate with --all-features (both backends on panics)
cargo test -p turul-a2a-client             # Client library
cargo check -p turul-a2a-client --target wasm32-unknown-unknown   # Client builds for wasm (ADR-033)
TURUL_WASM_E2E_URL=http://127.0.0.1:3014 CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
  cargo test -p turul-a2a-client --target wasm32-unknown-unknown --test wasm   # wasm client under Node; needs `cargo run -p post-task-hook-agent`
cargo test -p turul-a2a-aws-lambda         # Lambda adapter

# Storage backend parity tests (feature-gated)
cargo test -p turul-a2a --features sqlite --lib -- storage::sqlite
DATABASE_URL='postgres://user@localhost/a2a_test?host=/var/run/postgresql' cargo test -p turul-a2a --features postgres --lib -- storage::postgres --test-threads=1
A2A_DYNAMODB_TESTS=1 A2A_DYNAMODB_ENDPOINT=http://127.0.0.1:8000 cargo test -p turul-a2a --features dynamodb --lib -- storage::dynamodb --test-threads=1  # DynamoDB Local; skipped unless A2A_DYNAMODB_TESTS=1

# gRPC transport tests (feature-gated, ADR-014)
cargo test -p turul-a2a --features grpc --lib grpc::                # grpc module unit tests (error + service)
cargo test -p turul-a2a --features grpc --test grpc_tests           # gRPC end-to-end (all 11 RPCs + auth)
cargo test -p turul-a2a --features grpc --test spec_compliance      # 3-transport parity axis
cargo test -p turul-a2a --features grpc --test stream_contract_tests # stream contract on HTTP, JSON-RPC, gRPC (ADR-014 §2.3)

# Examples
cargo run -p echo-agent                    # Echo agent on :3000
cargo run -p auth-agent                    # Auth agent on :3001 (requires X-API-Key)
cargo run -p grpc-agent --bin grpc-agent   # gRPC agent example on :3005 (crate opts into turul-a2a/grpc internally)
cargo lambda watch -p lambda-agent         # Lambda agent via cargo-lambda
```

**All crate dependencies MUST use `workspace = true`** — versions are managed in root `Cargo.toml` `[workspace.dependencies]`. This includes dev-dependencies. Never put a version number in a crate's own `Cargo.toml` — add the dependency to the workspace root first, then reference it with `{ workspace = true }` in the crate.

**Parallel worktrees:** give each worktree its own `CARGO_TARGET_DIR`. Workspace crates hash identically across checkouts, so worktrees sharing a target dir overwrite each other's artifacts and link the wrong source.

## Git Conventions

- Commit messages: succinct, no Co-Authored-By attribution
- Do not push unless explicitly asked
- Two long-lived branches: `main` and the branch of the release in progress (`feat/0.3.0`), with one draft PR for it. Commit development work to that branch in meaningful increments; never stack branches or PRs on one another
- Version bumps follow SemVer per the user's global versioning rule (patch = compatible runtime, minor = contract change, major = breaking architecture). See `CHANGELOG.md` for per-release classification.

## CHANGELOG.md style

`CHANGELOG.md` is for **adopters, operators, and maintainers**, not project working history. Answer "what changed for someone consuming or operating these crates?"

**Do write:** the user-visible change (`### Added` / `### Changed` / `### Fixed` / `### Removed` / `### Compatibility`), the smallest concrete code/manifest impact (`sqlx 0.8 → 0.9`, `MSRV raised to 1.94`), and a one-line `### Verification` block when behaviour-sensitive (e.g. "SQLite storage parity tests passed") so operators know which surfaces were exercised.

**Do NOT write:** task / slice / phase / wave / round numbers, commit hashes, ADR section numbers or revision-list narration, "Proposed → Rejected → Accepted" disposition arcs, internal review-loop status (`adr-review`, `codex says`, `gates green`), enumerations of every clippy lint or transitive dep bump. Those live in commit messages, ADRs, PR descriptions, and `cargo update --verbose` output.

**ADR references in CHANGELOG:** `see ADR-023` is fine when it helps orient the release. Do NOT cite ADR section numbers or revision IDs — they rot and don't help adopters.

**Older entries:** don't churn historical releases. Apply the rule to the current draft and the next entry; once a release is cut, leave it alone.

**Litmus test:** can a downstream adopter, reading the entry, decide whether to bump and what (if anything) to change in their code? If yes, the entry is right-sized. If they need to read the diff to know, it's too detailed (or pointing the wrong way).

## Release & Publish (crates.io)

The workspace publishes 7 crates (proto, types, server, client, auth, aws-lambda, patterns). Publishing is irreversible (yank only hides). Never run `cargo publish` without explicit user instruction.

### Sequence (always in this order)

1. **Bump versions.** Edit `[workspace.package].version` in root `Cargo.toml`; every crate inherits via `version.workspace = true`. Also bump intra-workspace deps that carry an explicit version: the `[workspace.dependencies]` entries for `turul-a2a`, `turul-a2a-proto`, `turul-a2a-types`, `turul-a2a-aws-lambda` and `turul-a2a-patterns`, plus the `{ version = "X.Y.Z", path = "..." }` lines inside crates that depend on other workspace crates (crates.io rejects path-only deps, so both fields are required).
2. **Write the CHANGELOG entry.**
3. **Run the pre-publish gate:**
   - `cargo test --workspace` green
   - `cargo clippy --workspace --all-targets -- -D warnings` clean — and **lint each storage feature in isolation**, not just default and all-features. Dead code hides under any *superset* of features: an all-features run (`--features sqlite,postgres,dynamodb`) marks a helper used by *any* backend as live, so it cannot catch code that is dead under one backend alone. Run the matrix: default (no features), `--features sqlite`, `--features postgres`, `--features dynamodb`, and all three together — each must be clean. (Example: the TEXT-column JSON helpers are used by SQLite/DynamoDB but not PostgreSQL, which uses JSONB; they are gated to `any(feature = "sqlite", feature = "dynamodb")` so a Postgres-only build carries no dead code.) A module consumed only by feature-gated backends must itself be gated on those features.
   - `cargo fmt --all -- --check` clean
   - `cargo doc --no-deps --workspace` no warnings
   - `cargo clippy -p turul-a2a-client --target wasm32-unknown-unknown --all-targets -- -D warnings` clean, and the wasm test above green against a running `post-task-hook-agent`
   - `cargo package` warning-free for all publish crates **as one set** (`cargo package -p turul-a2a-proto -p turul-a2a-types -p turul-a2a -p turul-a2a-auth -p turul-a2a-client -p turul-a2a-aws-lambda -p turul-a2a-patterns --no-verify --allow-dirty`). Packaging crates one at a time misses dependency cycles: `turul-a2a` dev-depends on `turul-a2a-client` and `turul-a2a-auth`, which depend on `turul-a2a`, so those two root entries stay path-only (cargo strips path-only dev-deps).
4. **Commit the release-prep changes.** `cargo publish` refuses a dirty tree. Do not use `--allow-dirty` on real publishes — it is only for `cargo package` dry-runs.
5. **Push main.** `git push origin main`. If the push fails (merge conflict, branch protection, auth), stop and fix the local repo first. Do not publish from a tree that cannot be pushed.
6. **Tag and push the tag.** `git tag -a vX.Y.Z -m "Release X.Y.Z — <one-liner>"` then `git push origin vX.Y.Z`. The tag marks the commit that is about to be published.
7. **Publish in dependency order** (hard requirement — later crates cannot resolve otherwise):
   1. `turul-a2a-proto`
   2. `turul-a2a-types`
   3. `turul-a2a`
   4. `turul-a2a-client`, `turul-a2a-auth`, `turul-a2a-aws-lambda` (any order; none depend on each other)
   5. `turul-a2a-patterns` (depends only on proto + types, so it may go any time after step 2)

Authorize each `cargo publish` call separately. A prior "go ahead" does not authorize future releases.

### crates.io rate limit

- Re-publishes of *existing* crates are effectively unthrottled.
- New-crate registrations: ~5 per 30-minute window, then one new crate per ~10 minutes. Account-wide.
- On HTTP 429, cargo returns the exact reset time. Wait that long; do not retry sooner.

### Per-crate invariants

- **LICENSE files:** every publish crate has `LICENSE-APACHE` and `LICENSE-MIT` symlinks to `../../LICENSE-*`. When adding a new publish crate, add both symlinks or the `.crate` archive ships with only the SPDX identifier.
- **Proto location:** `crates/turul-a2a-proto/proto/` is canonical so `cargo package` includes it. The workspace-root `proto/` symlink preserves historical paths — do not replace it with a real directory.
- **Lambda example `doc = false`:** every Lambda example crate declares `[[bin]] name = "bootstrap"` (cargo-lambda requirement). Each has `doc = false` on the bin target so `cargo doc --workspace` does not collide on output filenames.

## Architecture

### Crate Structure

- `turul-a2a-proto` — prost-generated types from `a2a.proto`. Build.rs generates via `prost-build` + `pbjson-build`. JSON serialization uses camelCase (proto JSON mapping) via pbjson.
- `turul-a2a-types` — Ergonomic Rust wrappers over proto types. Publishable, no server/storage/auth deps. `#[non_exhaustive]` on all public types. State machine enforcement on `TaskState`.
- `turul-a2a` — Server + storage + HTTP/JSON-RPC/SSE transports (a `turul_http::Handler` on a `turul-rt` runtime, ADR-034) + auth middleware foundation. Feature-gated backends (in-memory default); SQL, DynamoDB and gRPC need the Tokio backend. `AgentExecutor` trait, `A2aMiddleware` trait, `A2aServer::builder()`.
- `turul-a2a-auth` — Concrete auth middleware: `BearerMiddleware` (JWT), `ApiKeyMiddleware`. Uses the external `turul-jwt-validator` crate.
- `turul-a2a-client` — Independent A2A client: discovery, send, get, cancel, list, auth, tenant. Builds for `wasm32-unknown-unknown` (HTTP+JSON only; no tokio in its dependencies, ADR-033).
- `turul-a2a-aws-lambda` — Lambda adapter: thin wrapper over the same request handler, request/response only (ADR-008).

### Preludes

- `turul_a2a::prelude::*` — server/agent authoring: `A2aServer`, `AgentExecutor`, `ExecutionContext`, `ValidationContext`, `A2aError`, `AgentCardBuilder`, `Task`, `Message`, `Part`, `Artifact`, `TaskState`, `TaskStatus`
- `turul_a2a_client::prelude::*` — client/caller: `A2aClient`, `ClientAuth`, `MessageBuilder`, `A2aClientError`, `ListTasksParams`, `SendResponse`, `ListResponse`, `StreamEvent`, `TypedSseEvent`, `TypedSseStream`, `artifact_text`, `first_data_artifact`; under `--features grpc` also re-exports `A2aGrpcClient` and `GrpcStreamResponses` (ADR-014 §2.7)

These are separate by design. Only add types that are genuinely part of the common happy path — do not turn preludes into "export everything."

### Proto Build Pipeline

`proto/a2a.proto` → `prost-build` (generates Rust structs) + `pbjson-build` (generates serde impls with camelCase JSON) → `turul-a2a-proto` crate → wrapped by `turul-a2a-types`

Google well-known types `google.protobuf.Struct` / `Value` map to `pbjson_types` via `compile_well_known_types()` + `extern_path`; `google.protobuf.Timestamp` maps to `turul_a2a_proto::Timestamp`, which serialises as Z-normalised RFC 3339 (proto3 JSON mapping).

### Known Exceptions

- **Push notification configs** use raw `turul_a2a_proto::TaskPushNotificationConfig` in storage traits and handler signatures. Adopter-facing surfaces (the `turul-a2a-client` push-config methods and the `turul-a2a-types::PushConfig` / `PushAuth` / `PushConfigPage` wrappers) are wrapper-first; the proto leakage is bounded to the storage/handler boundary, where the symmetry with the proto is the simpler contract. Keep this leakage isolated; do not let raw proto types spread into general handler/router code or back out into adopter call sites.
- **`last_chunk` on `append_artifact`** is transport metadata for SSE streaming. Storage does not persist completion state; the server layer forwards `last_chunk` to streaming subscribers.

### Server Wiring: Push Delivery Is Strict Opt-In (0.1.5+)

`.storage(storage)` wires storage traits only, even though all four first-party backends implement `A2aPushDeliveryStore` on the same struct (ADR-009 same-backend requirement). Push is opt-in at **three** points:

- **Agent card**: `capabilities.pushNotifications = true` (`AgentCardBuilder::push_notifications(true)`). Without it every push-config operation, and any inline `taskPushNotificationConfig`, is refused with `PushNotificationNotSupportedError` (A2A v1.0.1 §3.3.4).
- **Storage**: `InMemoryA2aStorage::new().with_push_dispatch_enabled(true)` (and equivalents per backend) so atomic commits write the pending-dispatch marker.
- **Builder**: `.push_delivery_store(storage.clone(), transport)` to register the consumer, with a `PushTransport` made from the outbound connector and TLS configuration.

The builder rejects inconsistent storage/builder configurations (ADR-013 §4.3); it does not cross-check the card flag. Non-push adopters need none of the three. The same rule applies to the other capability flags: `streaming` gates SendStreamingMessage/SubscribeToTask and `extendedAgentCard` gates GetExtendedAgentCard, and an unset flag means unsupported.

### Multi-Instance Streaming

- Cross-instance streaming subscription works via the shared event store: the `:subscribe` handler reads events from the durable store, polling at `STORE_POLL_INTERVAL` (`crates/turul-a2a/src/streaming/task_stream.rs`) when no same-instance broker wake-up arrives. That module is the one stream loop behind `SendStreamingMessage` and `SubscribeToTask` on all three transports (ADR-014 §2.3). Verified by `tests/d3_streaming_tests.rs` (cross-instance delivery through the store poll) and `tests/stream_contract_tests.rs`. `tests/distributed_tests.rs` covers request/response across instances sharing storage, not streaming.
- The in-process `TaskEventBroker` is a same-instance fanout optimization, not the source of truth — it short-circuits the poll loop when the subscriber happens to land on the instance that committed the event.
- Lambda exception: the adapter does not run the persistent cross-instance cancel-marker poller, so cross-instance cancellation propagation to a live executor on a different warm Lambda invocation is not currently supported (see `crates/turul-a2a-aws-lambda/src/lib.rs` module docs). Streaming subscription itself works.
- See ADR-008 for the durable event coordination contract.

### Executor Lifecycle After Cancel, Panic and Restart

- **Cancel**: `CancelTask` trips the executor's token. `cancel_abort_grace` later the executor is aborted unless it committed its own terminal through its sink — an earlier INPUT_REQUIRED/AUTH_REQUIRED does not count (`InFlightHandle::cancel_then_abort_after`; the cross-instance poller applies the same rule on the instance running the executor). `cancel_handler_grace` bounds only the handler's wait: if no terminal has landed by then, the handler commits the framework CANCELED and returns it. The terminal is the handler's framework CANCELED or whichever writer wins the CAS; the grace wait and that commit run detached from the request, so a dropped request still ends CANCELED. Work an executor spawned detached from its own future is not reached. ADR-012 §3.
- **Panic**: the supervisor commits FAILED ("executor panicked") through the sink; an aborted executor gets no commit from the supervisor. ADR-010 §4.4.
- **Blocking send**: once the executor's token is tripped by a cancel or a stall rather than the send's own soft deadline, the send re-reads the task every `cancel_handler_poll_interval` and returns it as soon as it is terminal, so a framework-committed terminal does not wait out the hard deadline.
- **Executor lease** (`A2aServerBuilder::executor_lease(ttl)`, opt-in): the lease is written before the turn commits WORKING, renewed every `ttl / 3` by each instance for its in-flight executors, and cleared when the executor exits having ended its turn (an aborted executor keeps it, so an unresolved task still expires into the reaper). A reaper on each instance fails SUBMITTED/WORKING tasks whose lease has expired, through `supervisor_list_expired_executor_leases`. Safe with several instances sharing one store when every instance runs the lease; tasks without a lease are never reaped. On DynamoDB the lease is a separate item in the tasks table (task writes replace the whole task item and would lose a concurrent renewal); every tasks-table read ignores it. The renewal, reaper and stall loops are spawned by `build()`, so every serving path (`serve`, `handler`, `grpc_router`) gets them. SQL stores must have the `lease_expires_at` column before the lease is enabled; stores are re-created, not migrated. ADR-029 §1.
- **Stall** (`A2aServerBuilder::executor_stall_timeout(timeout)`, opt-in): an executor that records no progress (an event committed through its `EventSink`, or `EventSink::heartbeat()`) for `timeout` is failed — unless its latest status is INPUT_REQUIRED/AUTH_REQUIRED, it committed a terminal, or it was cancelled — its token is tripped, and it is aborted after `timeout_abort_grace`. ADR-029 §2.
- **Retention**: only terminal tasks expire (SQL/in-memory filter on terminal states; on DynamoDB the task item, its artifacts and push configs get `ttl` only once the task is terminal). ADR-026 §2.
- **Idle tasks** (`A2aServerBuilder::idle_task_timeout(timeout)`, opt-in): a task whose status has been INPUT_REQUIRED/AUTH_REQUIRED for longer than `timeout` is committed CANCELED with an agent-role reason; a still-running local executor is aborted after `cancel_abort_grace`. Self-hosted servers sweep at build and every `timeout / 4` through `supervisor_list_idle_client_held_tasks`; on Lambda, `LambdaScheduledRecoveryHandler::with_idle_task_sweep` runs one sweep per tick (the Lambda builder keeps this option). ADR-026 §2a.
- **Graceful shutdown** (`RunningA2aServer::shutdown`, `A2aServer::shutdown`): an admission gate refuses new sends, streams end, executors get the grace, then cancel, abort and a FAILED terminal unless the task is terminal or waiting on its client. Dropping the server commits nothing.
- **Framework terminals**: every framework-committed terminal (cancel fallback, blocking hard timeout, unstarted-turn compensation, Lambda pre-dispatch cancel, lease reaper, stall watchdog, idle-task sweep, shutdown) goes through one helper, `commit_framework_terminal` in `router.rs`.

### Architecture Decision Records

Long-form rationale lives under `docs/adr/`. ADR refs belong in commit messages, PR descriptions, `CHANGELOG.md`, ADR cross-references, and `README.md` files. **They do NOT belong in code comments, docstrings, or rustdoc** — see §"Comment and Docstring Style" for the rule and the litmus test.

For non-trivial architecture changes, the ADR should be accepted before implementation starts.

### ADR-review agent — mandatory precommit gate

Before committing any change that touches `crates/`, `examples/`, `docs/adr/`, `CLAUDE.md`, `CHANGELOG.md`, or the root `Cargo.toml`, **dispatch the project-shared `adr-review` subagent** (`.claude/agents/adr-review.md`). It runs read-only checks for:

- Comment-style violations (ADR/§/Phase/Wave refs in code).
- Crate-visibility invariants (`turul-a2a-patterns` is published but stays out of every other publish crate's `[dependencies]`).
- Dep-direction invariants (`turul-a2a-patterns` does not depend on `turul-a2a`).
- Newtype bridge pattern (no orphan-rule-violating impls in examples).
- async_trait ergonomics (no visible `Pin<Box<dyn Future>>` in adopter-facing code).
- SKILL.md coverage for callable showcase skills.
- Wrapper-vs-raw-proto example policy.
- Build-artifact contamination (Go binaries, Python venvs, etc.).
- ADR drift — public API parity with binding contracts (`SkillError` variants, `ProgressState` excludes terminals, `SkillCard` constructor invariant, etc.).
- Proto SHA drift (re-verification trigger when `proto/a2a.proto` changes).

The agent reports findings with severity. **BLOCKERs and HIGHs MUST be addressed before the commit lands.** MEDIUMs and LOWs may be addressed in a follow-up commit if they aren't trivially fixable in scope.

The agent is read-only — it does not modify files. The user (or another agent) applies the fixes; the user (or `adr-review` rerun) verifies them.

### Example and API Surface Policy

- **Examples must prefer wrapper/helper APIs over raw proto mutation.** Repeated `as_proto().clone()` + manual proto construction in examples is a design smell — it signals the wrapper layer is missing a helper that should be designed.
- If a simple example needs generated-proto editing to do normal work (e.g., complete a task, add an artifact), stop and evaluate whether `Task`, `Artifact`, or related types are missing a helper method.
- Raw proto access (`as_proto()`, `as_proto_mut()`) is an escape hatch, not the primary path for common operations.
- **Bridge wrappers in examples must use named fields, not tuple newtypes.** When an example crate wraps a framework dependency to satisfy a trait the example is teaching about, the wrapped value is part of the lesson — the reader needs to see what role it plays. Use `struct ExampleProgressSink { event_sink: EventSink }` and `self.event_sink`, NOT `struct ExampleProgressSink(EventSink);` and `self.0`. The `.0` access discards the signal that the inner value is "the framework event sink" and turns the example into a puzzle. This rule applies to every `examples/*/src/*.rs` bridge that wraps a framework type whose name matters to the pattern (notably `EventSink`, `A2aClient`, `SkillCard`, etc.). It does NOT apply to library-internal newtypes around primitives like `pub struct ContextId(String)` — those are fine as tuple structs. The litmus: would a reader pasting the example into their own codebase need to know what's inside the wrapper to understand the pattern? If yes, name the field.

### Comment and Docstring Style

**Comments are human-facing documentation.** They must add value to a reader who has the code in front of them and no access to planning history, ADR section numbering, or internal review threads. The bar: a reader six months from now, with no project context, can act on the comment.

**Do not reference in code (comments, docstrings, rustdoc):**

- **ADR numbers or sections** (e.g. `ADR-021 §2.3`, `per §9 Q5`, `(§2.2 item 4)`). ADR section numbering shifts; a reader doesn't have the ADR open; even if they did, the section may have been renumbered.
- **Phase / slice / wave / step labels** (`phase A`, `Wave 8`, `D.2`, `step 6`, `Phase C`). Planning scaffolding that rots once the work ships.
- **Issue / PR / task numbers** (`fixes #123`, `per task #45`). Belongs in commit messages and PR descriptions, not source.
- **Internal review history** (`per codex review`, `per round 12`, `was YELLOW`). Even shorter half-life than ADR refs.

These labels mean something to whoever wrote them this week and **nothing** to a reader later. They leak planning artefacts into the public surface and corrode the codebase's signal-to-noise ratio.

**Do write:**

- **The invariant**: "Terminal states are not constructible through this trait — the `ProgressState` enum is non-exhaustive and excludes Completed/Failed/Canceled/Rejected by enumeration."
- **The contract**: "Hook implementations must be best-effort: a failure here MUST NOT abort the surrounding execution."
- **The "why" in timeless terms**: "Newtype required because Rust's orphan rule forbids implementing an external trait on an external type from a third crate."
- **Upstream-spec citations** (A2A spec section text + URL, proto line numbers). These have stable URLs and durable semantics; they're external anchors, not internal scaffolding. *Cite them sparingly and only when the comment would be incomplete without them.*

**Where ADR / phase / planning references DO belong:**

- Commit messages (cite ADR sections freely; they help future maintainers find the rationale).
- PR descriptions.
- `CHANGELOG.md` entries.
- ADR cross-reference sections within other ADRs (durable internal anchors between ADRs).
- The `README.md` of a crate or example (explicit human-facing documentation; ADR links here are useful navigation).

**Litmus test before writing a comment:**

1. Would this comment make sense to a reader who has never seen the project's planning docs? If no, rewrite.
2. Is the comment describing **what the code does** (redundant — the code already says that) or **why it exists / what invariant it preserves** (valuable)?
3. Does the comment reference a label (ADR section, phase, wave, task) that will rot? If yes, restate the underlying constraint in timeless terms.

### TDD Discipline

Tests are written from the A2A proto/spec FIRST, then implementation follows. If code disagrees with tests, re-check `proto/a2a.proto` before changing anything. Only change tests when the test is wrong relative to the normative source.

### Wire Format (from proto annotations)

- Send: `POST /message:send` (with `/{tenant}/message:send`)
- Stream: `POST /message:stream`
- Get task: `GET /tasks/{id=*}`
- Cancel: `POST /tasks/{id=*}:cancel`
- Subscribe: `GET` or `POST /tasks/{id=*}:subscribe` (proto annotation says GET, spec text says POST)
- Version: `A2A-Version` header or `?A2A-Version=` query; gRPC `a2a-version` metadata (required)
- Request Content-Type: `application/json` or `application/a2a+json`
- Response Content-Type: HTTP+JSON (including the well-known agent card, which also has the card type below) is `application/a2a+json` when `Accept` names it (or `Accept` is absent/wildcard and the request was `application/a2a+json`), otherwise `application/json`, with `Vary: Accept` (`Accept, A2A-Version` under `compat-v03`); JSON-RPC is always `application/json` (spec §9.1)
- Extended card: `GET /extendedAgentCard`
- Discovery: `GET /.well-known/agent-card.json`; the well-known card is `application/a2a-agent-card+json` when `Accept` names that type. Both card endpoints send `Cache-Control: max-age` (`private` on the extended card) and a weak content-hash `ETag`, and answer a matching `If-None-Match` with 304 (spec §8.6.1, ADR-032)
- JSON-RPC: `POST /jsonrpc` (all 11 methods, PascalCase)
- TaskState: `TASK_STATE_SUBMITTED`, `TASK_STATE_WORKING`, etc.
- Error (A2A v1.0.1 §5.4): TaskNotFoundError → 404/-32001, InvalidAgentResponseError → 500/-32006, every other A2A error → 400 (-32002..-32009); gRPC: NOT_FOUND / INVALID_ARGUMENT (ContentType) / INTERNAL (InvalidAgentResponse) / FAILED_PRECONDITION for the rest. `ErrorInfo.reason` is the discriminator
- All A2A errors MUST include `google.rpc.ErrorInfo` with reason + domain — HTTP in `error.details[]`, JSON-RPC in the `error.data[]` array

### Proto and Spec Compliance

Our vendored `proto/a2a.proto` is byte-identical to upstream `a2aproject/A2A:main/specification/a2a.proto` (SHA256 `945df6e3…2d1`, re-vendored 2026-10-22; semantically identical to the v1.0.1 tag). Per spec §1.4, the proto is "the single authoritative normative definition" for data objects and messages.

**HTTP route patterns follow the proto's `google.api.http` annotations** (`/message:send`, `/tasks/{id=*}`, etc.).

**Spec-aligned behaviors:**
- Streaming (both `SendStreamingMessage` and `SubscribeToTask`, all transports): first item is the Task snapshot (spec §3.1.2, §3.1.6), then only events above its sequence; streams close on terminal states and INPUT_REQUIRED, stay open across AUTH_REQUIRED. Terminal-task subscribe returns UnsupportedOperationError. Contract owned by ADR-014 §2.3, tested in `tests/stream_contract_tests.rs`
- Error codes: see the A2A v1.0.1 §5.4 table above (409/415/502 from v1.0.0 are gone)
- Query params: camelCase (historyLength, pageSize, pageToken, contextId)
- contextId/taskId mismatch rejection on continuation (spec §3.4.3)

**Release scope.** turul-a2a is tested against the current upstream A2A v1.0 proto (`proto/a2a.proto`) and implements the core HTTP+JSON and JSON-RPC server surfaces covered by that vendored contract. As of 0.2.0 there are no known gaps against A2A v1.0.1 on the covered surfaces. ListTasks sorts by status timestamp DESC (task id tie-break) on all four backends, honours `statusTimestampAfter`, rejects `pageSize` outside 1..=100 and returns an empty `nextPageToken` on the final page; the cursor encodes `<status timestamp>|<task id>`. Persisted task state is the proto wire name (`TaskState::wire_name`). The spec-compliance suite (`tests/spec_compliance.rs`), the stream contract suite (`tests/stream_contract_tests.rs`) and the capability suite (`tests/capability_tests.rs`) run on HTTP+JSON, JSON-RPC and gRPC.

**Out of scope for the framework release:**
- gRPC transport on AWS Lambda (ADR-014 §2.6: Lambda lacks persistent HTTP/2). The feature itself is fully wired for self-hosted targets (ECS / Fargate / AppRunner / Kubernetes / bare VMs) — see [ADR-014](docs/adr/ADR-014-grpc-transport.md) and `examples/grpc-agent`.
- Deployment-layer transport requirements: TLS 1.2+ (spec §7.1) and gzip (§11.4) are met at the reverse proxy / load balancer, not framework-enforced.
- Deeper per-skill security-scheme semantics (agent-level only; see "Deferred").

Before describing a release as "A2A v1.0 compliant", re-verify the vendored `proto/a2a.proto` SHA256 still matches `a2aproject/A2A:main/specification/a2a.proto` (AGENTS.md "Version Hygiene" and "Compliance Audit Gate").

### Deferred (ordered by priority)

1. **Skill-level `security_requirements` enforcement at request time** — blocked on upstream proto adding a normative skill binding on `Message`. ADR-015 ships declaration-only advertisement with post-merge truthfulness validation; runtime gatekeeping for a specific skill remains adopter responsibility inside `AgentExecutor`.
