# Repository Guidelines

## Current State

- 7 publish crates (proto, types, server, client, auth, aws-lambda, patterns), 20 example crates, 29 ADRs.
- Targets A2A v1.0.1: the vendored `proto/a2a.proto` is byte-identical to upstream `main`, which differs from the v1.0.1 tag only in comments.
- **Strong for** (server deployment):
  - Durable event coordination: atomic task+event writes with terminal-preservation CAS on all four storage backends (in-memory, SQLite, PostgreSQL, DynamoDB).
  - Multi-instance request/response correctness and cross-instance streaming subscription via shared backend. Verified by `tests/distributed_tests.rs` and `tests/d3_streaming_tests.rs`.
  - Executor `EventSink` with spawn-and-track, two-deadline blocking timeout, and cross-instance cancellation propagation via the in-process cancel-marker poller (ADR-010, ADR-012). A cancelled executor that ignores the token is aborted after `cancel_abort_grace`; an executor panic leaves its task FAILED.
  - Opt-in executor lease (`executor_lease(ttl)`, safe on a shared multi-instance store) fails SUBMITTED or WORKING tasks whose server stopped renewing them; opt-in stall timeout (`executor_stall_timeout`) fails tasks whose executor stops reporting progress (ADR-029, superseding ADR-028).
  - Opt-in idle-task timeout (`idle_task_timeout`) cancels INPUT_REQUIRED or AUTH_REQUIRED tasks whose client has been silent past the timeout, so they expire under terminal-only retention; on Lambda the scheduled-recovery handler runs the sweep (ADR-026).
  - Auth middleware (Bearer JWT + API Key), client library.
- **Lambda adapter** supports request/response, buffered-streaming SSE against the shared event store, and ADR-013 push-delivery recovery via stream and scheduled workers. Same-invocation cancellation works. The Lambda adapter does **not** run the persistent cross-instance cancel-marker poller that the server runtime uses, so cross-instance cancellation propagation to a live executor on a different warm Lambda invocation is not currently supported; see `crates/turul-a2a-aws-lambda/src/lib.rs` module docs for the exact scope.
- Compliance and maturity claims still require a fresh upstream-spec diff per the Version Hygiene and Compliance Audit Gate sections before new public claims land.

## Source of Truth

When working on `turul-a2a`, use these authorities in this order:

1. The current A2A v1.x Protocol Buffers definition (`a2a.proto`) from the official A2A definitions page.
2. The current A2A specification and topic pages from `https://a2a-protocol.org/latest/`.
3. Local repository policy in this file.
4. Local repository guidance in `CLAUDE.md`.
5. Existing patterns from [`turul-mcp-framework`](https://github.com/aussierobots/turul-mcp-framework).

If these conflict, the normative A2A proto wins for wire-level behavior.

## Default Role In This Repo

- Default stance: act as a critic and architecture reviewer first.
- Prioritize:
  - A2A spec compliance
  - architecture quality
  - boundary discipline
  - test quality
  - auth and deployment correctness
- Do not make implementation changes unless the user explicitly asks for code changes.
- For review requests, lead with concrete findings, not summaries.

## Response Style

- Answer the user's direct question first.
- Keep responses concise. Prefer the shortest answer that preserves the key technical caveat or next action.
- Do not overexplain settled context, repeat long prior histories, or restate every passing gate unless the user asks for that detail.
- When advising a go/no-go decision, state the decision clearly, then list only blocking issues and essential guardrails.
- Separate confirmed facts from assumptions. If a claim depends on freshness, say what was verified and when.
- For review requests, emit findings first. If there are no findings, say that directly and mention only residual risk that should affect the decision.

## Non-Negotiable A2A Rules

### Proto-First

- The A2A proto is normative. Do not hand-author wire contracts as the primary source of truth.
- Prefer a proto-first architecture:
  - generate core protocol types from `a2a.proto`
  - add ergonomic wrapper/conversion layers only where justified
  - keep generated and public wrapper boundaries explicit
- If a hand-written type differs from proto naming, cardinality, enum values, or route shape, treat that as a compliance bug.

### Version Hygiene

- Always verify the current A2A version before making protocol claims.
- Before claiming A2A compliance, protocol completeness, or "latest spec" support, perform a fresh diff between the vendored `proto/a2a.proto` and the current upstream A2A proto/spec revision being targeted.
- If the repo is intentionally pinned to an older upstream revision, document that explicitly and do not describe the implementation as compliant with the latest spec.
- Do not mix older `v0.1`/`v0.2`/`v0.3` field names or routes into v1.x planning.
- Common drift risks that must be checked explicitly:
  - `.well-known/agent-card.json` vs older `.well-known/agent.json`
  - `/extendedAgentCard` vs older authenticated card paths
  - `/message:send` and `/message:stream` vs older `/messages`
  - `TASK_STATE_SUBMITTED` vs older `PENDING`
  - `history` vs `messages`
  - `message_id` / `messageId` vs ad hoc `id`
  - `Part` oneof `text` / `raw` / `url` / `data` vs stale discriminator models

### Wire Truthfulness

- JSON-RPC method names, HTTP routes, query fields, and JSON field casing must match the current A2A definitions exactly.
- Do not "normalize" the protocol into cleaner local names at the wire boundary.
- Wrapper APIs may be ergonomic internally, but boundary codecs must remain exact.

## Architecture Guardrails

### Keep Core Publishable

- The core protocol/types crate must remain publishable independently.
- Do not couple the publishable core to:
  - private or adopter-specific crates
  - auth middleware
  - storage backends
  - AWS Lambda runtime

### Preferred Boundary Split

Mirror the good parts of `turul-mcp-framework`, but do not force a one-to-one crate explosion before it is earned.

Preferred separation:

1. Protocol/types layer
2. Storage abstraction layer
3. Server/transport layer
4. Optional auth integration layer
5. Optional client layer
6. Optional Lambda adapter

Rules:

- Keep protocol concerns out of storage and transport crates.
- Keep auth optional and middleware-based.
- Keep deployment adapters thin.
- Avoid baking adopter-specific assumptions into general-purpose crates.

### Storage Pattern

Storage should follow the trait-plus-backends pattern used in `turul-mcp-framework`:

- in-memory
- SQLite
- PostgreSQL
- DynamoDB

Requirements:

- one authoritative trait surface
- parity tests shared across backends
- feature-gated backend dependencies
- clear error model
- explicit pagination contract

Do not add backend-specific behavior to the public semantics unless the protocol requires it.

### Auth Pattern

Auth is resource-server side only: middleware validates caller credentials (JWT via `turul-jwt-validator` in `turul-a2a-auth`, API keys, or a custom `A2aMiddleware`); issuing tokens is out of scope.

Rules:

- Keep auth out of the core crate.
- Do not assume any one identity provider; issuer, audience and JWKS are configuration.
- Identity providers are configuration; if a provider-specific dependency is ever unavoidable, it goes in an opt-in auth crate, never the core.

## Testing Policy

### Test-First

- Tests derived from the spec and proto come first.
- Do not change tests to fit buggy implementation behavior.
- If code and tests disagree, re-check the current A2A proto and spec before changing either.

### Required Test Layers

Any serious implementation plan should include:

1. Unit tests for wire types and enum/value mapping
2. State-machine tests for task lifecycle transitions
3. Storage parity tests across all backends
4. HTTP binding tests
5. JSON-RPC binding tests
6. Streaming/SSE tests
7. Auth scoping tests
8. End-to-end compliance scenarios

### Compliance Focus

Tests should verify protocol behavior, not just Rust internals:

- exact route shapes
- exact JSON field names
- exact enum/string mapping
- pagination fields and limits
- task history semantics
- streaming event ordering
- auth-required and input-required behavior
- truthful capability advertisement

### Compliance Audit Gate

- A vendored proto is not, by itself, proof of current upstream compliance.
- Before approving work that is described as "A2A compliant", "spec complete", or equivalent, verify whether the vendored proto/spec snapshot still matches the latest official upstream revision the repo claims to target.
- If drift exists, classify it explicitly:
  - intentional version pin
  - local bug relative to the pinned revision
  - latest-upstream compliance gap
- Do not collapse those categories into one generic "spec bug" bucket.

## Review Discipline

When reviewing plans, docs, or code in this repo, always check:

### A2A Compliance

- Is the plan based on the current v1.x definitions, not stale examples?
- Are the HTTP bindings taken from proto annotations?
- Are JSON names derived from proto JSON mapping?
- Are task states current and complete?
- Are `Part` semantics current and complete?
- Are well-known discovery paths current?

### Architecture

- Is the protocol/types crate independent?
- Are storage abstractions backend-neutral?
- Is auth optional?
- Is Lambda an adapter, not a second server implementation?
- Is the plan minimal enough for the repo’s current bootstrap state?

### Best Practices

- No unnecessary new abstraction layers
- No speculative crates without a clear boundary
- No coupling to private or adopter-specific code in public core APIs
- No docs that claim behavior without tests

## Planning Rules

- Plans must separate:
  - mandatory now
  - optional later
  - deferred future work
- Do not present a large multi-crate shape as mandatory if a smaller initial cut can preserve the same public architecture.
- If the spec offers multiple bindings, explicitly state which bindings are in scope for the first release and which are deferred.
- Because proto is normative, plans must state how generated types are managed:
  - generated directly as public API
  - or wrapped behind a stable public layer

## Guidance For This Repo Specifically

- Use `turul-mcp-framework` as the reference for:
  - storage traits/backends
  - builder ergonomics
  - middleware boundaries
  - Lambda adapter layering
  - parity-test patterns
- For auth, follow OAuth 2.1 and RFC 6750:
  - JWT issuer/audience discipline
  - JWKS validation expectations
  - separation between Authorization Server and resource server responsibilities
- Do not assume MCP semantics transfer directly to A2A:
  - A2A tasks are the state carrier
  - transport/session assumptions differ
  - task lifecycle and message model differ materially

## Commands

```bash
scripts/fetch-turul.sh   # once per checkout: turul-rt and turul-http into .turul/
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

## Example and API Surface Rules

- Examples and user-facing sample code must prefer wrapper/task helper APIs over direct `as_proto().clone()` mutation.
- If a common operation (complete a task, add an artifact, set status) requires manual proto construction in an example, that is a signal that the wrapper surface is missing a helper method. Design the helper first, then update the example.
- Repeated raw proto surgery in examples or tests is a review blocker — it teaches users the wrong pattern and bypasses the wrapper boundary the project claims to maintain.
- Raw proto access is an escape hatch for unusual cases, not the primary development path.
- Bridge wrappers in `examples/*/src/*.rs` must use named-field structs, not tuple newtypes, when the wrapped value is part of the pattern being taught. Write `struct ExampleProgressSink { event_sink: EventSink }` with `self.event_sink`, NOT `struct ExampleProgressSink(EventSink);` with `self.0`. Reason: the inner value's role is the lesson; `.0` discards that signal. The rule does not ban tuple newtypes in library code (small domain wrappers like `pub struct ContextId(String)` are fine) — it applies only to example bridges where the wrapped framework type is what the reader is meant to recognise.

## Documentation Rules

- Keep `AGENTS.md` as the repo policy authority for agent behavior in this repo.
- Keep `CLAUDE.md` concise and operational.
- If both files exist and conflict, `AGENTS.md` wins.
- Do not document speculative endpoints or field names as if implemented.
- Code comments, rustdoc, and test comments must describe the stable behavior, invariant, or public contract of the code as it exists. They must be useful to a framework adopter or maintainer reading the code in isolation.
- Do not add ADR numbers, section symbols, implementation phases, task numbers, review cycles, temporary branch state, or agent workflow labels to source comments, rustdoc, or test comments. If historical context is needed, put it in ADRs, READMEs, changelogs, issues, or commit messages instead.
- Spec references in comments are allowed only when they clarify a live protocol invariant that cannot be stated clearly in plain language; prefer naming the invariant directly over citing a section number.
- If a behavior is temporary while a feature is being built, keep that explanation in planning docs, ADR amendments, issues, or commit messages. In source comments, state the current contract plainly and add a TODO only when it names the concrete missing behavior and removal trigger, not the internal phase that will deliver it.
- Architectural decisions made during planning or implementation should be captured later as ADRs under `docs/adr/`.
- For meaningful architecture changes, require the ADR to be written and accepted before implementation proceeds.
- `CHANGELOG.md` is for adopters, operators, and maintainers — not project working history. Each entry answers "what changed for someone consuming or operating these crates?" Use `### Added` / `### Changed` / `### Fixed` / `### Removed` / `### Compatibility` headings and an optional one-line `### Verification` block for behaviour-sensitive changes. Do NOT include task / slice / phase / wave / round numbers, commit hashes, ADR section numbers, revision-list narration, internal review status (`adr-review`, `gates green`), or exhaustive enumerations of clippy lints / transitive deps. Those belong in commit messages, ADRs, and PR descriptions. ADR references like `see ADR-023` are fine when they orient the release; do not cite section numbers or revision IDs. Litmus: can an adopter decide from the entry whether to bump and what (if anything) to change in their code? If not, rewrite or trim.

## Final Review Standard

Before approving any implementation plan for `turul-a2a`, the plan should satisfy all of the following:

- proto-first compliance is explicit
- stale pre-v1 A2A names are removed
- core crate remains publishable and auth-free
- storage pattern matches the Turul backend discipline
- auth integration is optional and isolated
- local binary and AWS Lambda deployment paths are both addressed
- unit, parity, streaming, auth, and e2e compliance tests are part of the plan
- tests are written to the protocol, not retrofitted to implementation
