# turul-a2a

A2A Protocol v1.0 server framework.

Provides the server side of the
[A2A Protocol](https://github.com/a2aproject/A2A): a typed `AgentExecutor`
trait, HTTP + JSON-RPC transports, Server-Sent Events streaming, and a
storage abstraction with four parity-proven backends.

## Serving

`A2aServer::serve(listener)` takes a `turul-rt` listener or a `turul_http` TLS listener and
returns a `RunningA2aServer`; dropping it stops the server, `shutdown()` drains it first.
`A2aServer::handler()` gives the same server as a `turul_http::Handler` for an application that
runs its own; stop that one with `A2aServer::shutdown(grace)`.

On the native backend the server splits work by class. Reads, cancels and subscriptions are
`Control`; executors are `User`, or `Cpu` through `A2aServerBuilder::executor_class` or
`AgentExecutor::task_class`. Give a class threads of its own to keep it from waiting:

```rust,ignore
#[turul_rt::main(control_workers = 1, compute_workers = 4)]
```

The Tokio backend accepts classes and schedules them all alike.

## Feature flags

| Flag         | Purpose                                                          |
|--------------|------------------------------------------------------------------|
| `in-memory`  | Default. Volatile in-process storage.                            |
| `sqlite`     | SQLx SQLite backend with atomic task + event writes.             |
| `postgres`   | SQLx PostgreSQL backend.                                         |
| `dynamodb`   | AWS DynamoDB backend with TTL.                                   |
| `grpc`       | Optional gRPC transport (tonic). HTTP-only deployments pay zero tonic weight. |
| `compat-v03` | Opt-in compatibility shim for `a2a-sdk 0.3.x` / Strands clients. |

## Storage wiring

Push is strict opt-in at three points:

- **Agent card**: declare `capabilities.pushNotifications = true` (`AgentCardBuilder::push_notifications(true)`); otherwise push-config operations and inline push configs return `PushNotificationNotSupportedError` (A2A v1.0.1 §3.3.4).
- **Storage**: `InMemoryA2aStorage::new().with_push_dispatch_enabled(true)` (and equivalents per backend) so atomic commits write the pending-dispatch marker.
- **Builder**: `.push_delivery_store(storage.clone(), transport)` to register the consumer, with a `PushTransport` made from the outbound connector and TLS configuration.

`.storage(storage)` wires the framework's storage traits (task storage, event store, atomic store, push delivery store, cancellation supervisor) from a single backend. Cross-instance correctness for streaming and push delivery requires they all live on the same backend; the builder enforces this.

```rust
let storage = InMemoryA2aStorage::new(); // or SqliteA2aStorage, PostgresA2aStorage, DynamoDbA2aStorage
A2aServer::builder()
    .executor(MyAgent)
    .storage(storage)
    .build()?;
```

## Durable event coordination

Task state and streaming events are written atomically via
`storage::A2aAtomicStore`. The event store is the source of truth; the
in-process broker is a local wake-up signal. Streaming works across
instances when all replicas share a backend (PostgreSQL, DynamoDB).
Both streaming RPCs open with the `Task` snapshot and then deliver only
events committed after it; a client that loses its stream reconnects
by subscribing again and receives a fresh snapshot. Subscribing to an already-terminal task returns
`UnsupportedOperationError` per A2A v1.0 §3.1.6 — use `GetTask` to
retrieve the final state.

## Multi-instance streaming

The in-process event broker provides local fanout for attached
clients on the same instance only. Shared task storage solves
request/response correctness across instances; cross-instance
streaming coordination relies on the durable event store and its
per-task event sequence.

## gRPC

A third transport alongside HTTP+JSON and JSON-RPC, behind the
`grpc` feature. The default dependency tree does not include tonic.

```bash
cargo build -p turul-a2a --features grpc

# Example server + client
cargo run -p grpc-agent --bin grpc-agent
cargo run -p grpc-agent --bin grpc-client -- send "hello"
cargo run -p grpc-agent --bin grpc-client -- stream "hello"
```

All 11 `lf.a2a.v1.A2AService` RPCs are served via
`A2aServer::grpc_router()`; `A2aServer::handler()` gives the HTTP side
of the same server, so one process serves both over one shared state.
Both run the same auth middleware.
Streaming consumes the same durable event store and stream contract
as SSE. `grpc-reflection` and
`grpc-health` are optional sub-features.

The client wrapper `turul_a2a_client::grpc::A2aGrpcClient` ships
under the same feature flag. Not available under
`turul-a2a-aws-lambda` (Lambda lacks persistent HTTP/2).

## Examples

See `examples/echo-agent`, `examples/auth-agent`, and `examples/grpc-agent`
in the repository for runnable end-to-end demos.

See the [workspace README](../../README.md) for the project overview
and crate map.

## License

Licensed under either [MIT](../../LICENSE-MIT) or
[Apache 2.0](../../LICENSE-APACHE) at your option.
