# ADR-006: SSE Streaming Architecture and last_chunk Semantics

- **Status:** Accepted
- **Date:** 2026-04-10

## Context

A2A defines streaming via `POST /message:stream` (send + stream) and `GET /tasks/{id=*}:subscribe` (subscribe to existing task). Events are `TaskStatusUpdateEvent` and `TaskArtifactUpdateEvent` wrapped in `StreamResponse`. `TaskArtifactUpdateEvent` has `append` and `last_chunk` boolean fields for incremental artifact delivery. The question: should `last_chunk` be persisted as completion state, or treated as transport metadata?

## Decision

In-process `TaskEventBroker` using `tokio::sync::broadcast` for multi-subscriber fan-out per task.

- `POST /message:stream` commits the start of the turn, snapshots the task, subscribes, spawns the executor in the background, and returns the SSE stream.
- `GET /tasks/{id}:subscribe` verifies task exists and is non-terminal, subscribes, and opens with a `Task` snapshot. The stream contract shared by both streaming RPCs and all transports (first item, close policy, send-target resolution) is owned by ADR-014 §2.3.
- `last_chunk` is transport-level metadata only in v0.1 -- forwarded to streaming subscribers but not persisted in storage.
- The `append` flag IS implemented in storage: `append=true` with matching `artifact_id` appends parts to existing artifact.

**Single-instance limitation:** The broker is in-process only — a local optimization for attached clients on the same instance, not a cross-instance coordination mechanism. This affects any multi-instance deployment (Lambda, load-balanced binaries, ECS/Fargate, Kubernetes, rolling deploys). D3 (ADR-008) addresses this with a durable event store where the in-process broker becomes a cache, not the source of truth.

## Consequences

- **Streaming works for single-instance deployments.** The in-process broker is sufficient for v0.1 targets.
- **`last_chunk` can be upgraded to persisted state** in a future version without breaking the storage trait (the parameter already exists).
- **Broker cleanup on terminal state prevents memory leaks.** Subscriptions are dropped when a task reaches a terminal status.
- **Multi-subscriber fan-out is proven by parity tests.** Both HTTP SSE and JSON-RPC streaming exercise the same broker path.

## Revision log

- 2026-04-10 — Initial acceptance.
- 2026-10-22 — Subscribe opens with a `Task` snapshot, not a status event. The cross-transport stream contract now lives in ADR-014 §2.3.
- 2026-12-29 — SSE is written through `turul-sse`: a client that does not take an event within 10 seconds is disconnected, and there is no size limit on an event. The stream contract is unchanged.
