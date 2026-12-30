# ADR-008: Lambda Adapter and Multi-Instance Streaming Coordination

- **Status:** Accepted
- **Date:** 2026-04-11
- **Superseded / refined by:** [ADR-013](ADR-013-lambda-push-delivery-parity.md)
  for push-notification delivery. ADR-013 §4.4 makes the
  correctness-critical statement that a Lambda invocation starts no
  push fan-out; push
  recovery requires external triggers (DynamoDB Stream +
  EventBridge Scheduler) implemented by the
  `LambdaStreamRecoveryHandler` and `LambdaScheduledRecoveryHandler`
  in `turul-a2a-aws-lambda`.

## Context

turul-a2a needs an AWS Lambda deployment path. The current SSE streaming architecture (ADR-006) uses an in-process `TaskEventBroker` (`tokio::sync::broadcast`) that is **single-instance only**. This limitation is not Lambda-specific — it affects any multi-instance deployment:

- Lambda (each invocation is a separate process)
- 2+ binaries behind a load balancer
- ECS/Fargate with multiple tasks
- Kubernetes with multiple pods
- Rolling deploys with concurrent instances

The core issue: the in-process broker provides local live fanout to currently attached clients on the same instance. It does not provide cross-instance event delivery or replay. Shared task storage (DynamoDB, PostgreSQL) solves request/response correctness across instances, but does not solve streaming coordination.

## Decision

### D2 Scope: Request/Response Subset

D2 delivers the Lambda adapter for the **request/response-compatible subset** of A2A operations. Streaming endpoints are explicitly unsupported in any multi-instance deployment until D3 provides durable streaming coordination.

**Supported (D2):**
- `POST /message:send` — full support (synchronous execution, returns `SendMessageResponse`)
- `GET /tasks/{id}` — full support
- `POST /tasks/{id}:cancel` — full support
- `GET /tasks` — full support
- `POST/GET/DELETE` push notification configs — full support
- `GET /.well-known/agent-card.json` — full support
- `GET /extendedAgentCard` — full support
- `POST /jsonrpc` — all request/response methods

**Streaming (now supported via D3 durable event store):**
- `POST /message:stream` — SSE via durable store (buffered on Lambda)
- `GET /tasks/{id}:subscribe` — SSE replay from durable store
- JSON-RPC `SendStreamingMessage` / `SubscribeToTask` — SSE with JSON-RPC envelopes

Lambda streaming is request-scoped (buffered SSE, not persistent channels). The durable event store ensures events survive across invocations. See ADR-009.

### Adapter Architecture: Thin Wrapper

The Lambda adapter wraps the existing `axum::Router` without modifying `turul-a2a` core. Zero changes to the server crate.

```
Lambda Event (API Gateway / Function URL)
  → lambda_to_axum_request() (strip spoofed headers, inject authorizer context)
  → (streaming supported via durable event store since D3)
  → TransportComplianceLayer (A2A-Version, Content-Type)
  → AuthLayer (reads headers or LambdaAuthorizerMiddleware)
  → axum Router (same handlers as local server)
  → axum_to_lambda_response()
  → Lambda Response
```

### Auth: API Gateway Authorizer Mapping

API Gateway authorizers produce a context (e.g., `{ "userId": "user-123", "tenantId": "acme" }`). The Lambda adapter injects this as synthetic `x-authorizer-*` headers before the request reaches the Tower auth stack.

**Trust boundary rule:** The adapter MUST strip any client-supplied `x-authorizer-*` headers from the incoming request before injecting authorizer context. Only data from Lambda's `requestContext.authorizer` is trusted to populate these headers. This prevents spoofing where an external caller sends fake headers to bypass authentication.

What is mapped today (added 2026-10-22): API Gateway v1 — each string field of `requestContext.authorizer`; API Gateway v2 — the JWT authorizer's `jwt.claims`. A v2 Lambda-authorizer context and ALB events inject nothing. Pinned by `adapter::tests::{apigw_v2_jwt_claims_survive_and_forged_headers_are_stripped, apigw_v1_authorizer_context_survives_and_forged_headers_are_stripped, strips_client_supplied_authorizer_headers}`: a legitimate authorizer value reaches the router under its `x-authorizer-*` name even when the client forged the same header, and every other client-sent `x-authorizer-*` header is dropped.

`LambdaAuthorizerMiddleware` (implements `A2aMiddleware`) reads these adapter-injected headers and constructs `AuthIdentity::Authenticated`. This does NOT bypass the auth stack — it IS a registered middleware, same as `BearerMiddleware` or `ApiKeyMiddleware`.

### Storage: DynamoDB (D1)

Lambda uses the existing `DynamoDbA2aStorage` from D1. No new tables or traits needed for request/response operations.

### D3: Durable Streaming Coordination (Future — Not Lambda-Specific)

Cross-instance streaming requires durable event coordination that works for **any** multi-instance deployment, not just Lambda. The architecture needs:

1. **Durable event store** — source of truth for task events with monotonic IDs. DynamoDB table (`a2a_task_events`, PK=taskId, SK=eventSequence) or equivalent.
2. **Replay semantics** — `get_events_after(sequence)` from the snapshot's sequence. (Client-driven `Last-Event-ID` replay was removed on 2026-10-22; see ADR-014 §2.3 item 3.)
3. **Cross-instance notification** — optional SNS/EventBridge/Redis for wake/fanout. Polling the durable store is acceptable but higher latency.
4. **New trait** — `A2aEventStore` or extension of existing storage traits.

The in-process `TaskEventBroker` remains as a **local optimization** for attached clients on the same instance. The durable event store is the source of truth; local broadcast is a cache for live connections.

D3 gets its own ADR when prioritized.

### What Is Only Optimization, Not Correctness-Critical

- Cold-start caching / `OnceCell` for DynamoDB client
- Local connection manager reuse
- Instance-local broadcast (the in-process broker is inert on Lambda but harmless)

## Verification Scope

**D2 proves:** The Lambda adapter correctly wraps the same router/middleware stack for request/response operations in a single-instance Lambda runtime. Verified locally with cargo-lambda.

**D2 does NOT prove:** Multi-instance behavior under shared storage. Cross-instance request/response (create on instance A, fetch on instance B) requires a separate distributed verification pass against a real shared backend (DynamoDB). This is a future verification task, not part of D2.

**D3 proves (future):** Cross-instance streaming/subscription coordination. Subscriber on instance A + producer on instance B is the architecture gap D3 solves.

## Consequences

- Lambda adapter works for the request/response A2A surface (11 of 13 proto RPC methods) in single-instance execution
- Streaming is honestly scoped as "not supported in multi-instance deployments" rather than silently broken
- The adapter requires zero changes to `turul-a2a` core
- Auth mapping from API Gateway authorizers uses the same middleware stack
- Distributed multi-instance verification (two instances, shared backend, alternating requests) is a separate future task
- Full streaming parity (D3) applies to all multi-instance deployments, not just Lambda

## Revision log

- 2026-10-22 — `Last-Event-ID` replay removed (ADR-014 §2.3 item 3).
- 2026-10-22 — Trust boundary: recorded which authorizer sources are mapped and the tests that pin the strip-then-inject order.
- 2026-11-16 — Header: a Lambda invocation starts no push fan-out (ADR-013 §4.4).
- 2026-12-29 — The adapter calls the same request handler as the self-hosted server, with one request context per invocation carrying the Lambda deadline. Streaming paths are refused before the handler.
