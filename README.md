[Project website](https://aussierobots.com.au/turul-a2a.html) · [Turul family](https://aussierobots.com.au/turul.html)

# turul-a2a

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/turul/logo-dark.png">
  <img src="docs/assets/turul/logo-light.png" alt="Turul A2A" width="600">
</picture>


[![crates.io](https://img.shields.io/crates/v/turul-a2a.svg)](https://crates.io/crates/turul-a2a)
[![docs.rs](https://docs.rs/turul-a2a/badge.svg)](https://docs.rs/turul-a2a)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

Rust implementation of the [A2A (Agent-to-Agent) Protocol v1.0](https://a2a-protocol.org/).

Proto-first: types are generated from the normative `proto/a2a.proto` (package `lf.a2a.v1`) via `prost` + `pbjson`, then wrapped in ergonomic Rust types. Wire format is interop-tested against the official [Go A2A SDK](https://github.com/a2aproject/a2a-go).

## Crates

| Crate | docs.rs | Description |
|-------|---------|-------------|
| `turul-a2a-proto` | [📖](https://docs.rs/turul-a2a-proto) | Proto-generated types with camelCase JSON via pbjson |
| `turul-a2a-types` | [📖](https://docs.rs/turul-a2a-types) | Ergonomic wrappers, state machine, `#[non_exhaustive]` |
| `turul-a2a` | [📖](https://docs.rs/turul-a2a) | Server framework: HTTP + JSON-RPC + SSE, storage, middleware |
| `turul-a2a-auth` | [📖](https://docs.rs/turul-a2a-auth) | Bearer JWT and API key middleware |
| `turul-a2a-client` | [📖](https://docs.rs/turul-a2a-client) | Client library: discovery, send, stream, subscribe; builds for wasm32 (browser or Node) |
| `turul-a2a-aws-lambda` | [📖](https://docs.rs/turul-a2a-aws-lambda) | AWS Lambda adapter |
| `turul-jwt-validator` | [📖](https://docs.rs/turul-jwt-validator) | Local JWT validator with JWKS caching |

## Quick start

```toml
[dependencies]
turul-a2a = "0.3"
turul-a2a-client = "0.3"
turul-a2a-proto = "0.3"
turul-rt = { version = "0.0.1", features = ["native"] }
turul-http = { version = "0.0.1", features = ["hyper"] } # the client's connector
async-trait = "0.1"
```

The server and the client run inside a [`turul-rt`](https://github.com/aussierobots/turul-rt)
runtime, native or Tokio (feature `tokio`, `#[turul_rt::main(backend = "tokio")]`). SQL and
DynamoDB storage, gRPC, Lambda and bearer authentication need the Tokio backend.

```bash
cargo run -p echo-agent     # runs on :3000

curl -X POST http://localhost:3000/message:send \
  -H 'Content-Type: application/json' -H 'a2a-version: 1.0' \
  -d '{"message":{"messageId":"1","role":"ROLE_USER","parts":[{"text":"hello"}]}}'
```

## Server

```rust
use turul_a2a::prelude::*;

struct MyAgent;

#[async_trait::async_trait]
impl AgentExecutor for MyAgent {
    async fn execute(&self, task: &mut Task, message: &Message, _ctx: &ExecutionContext)
        -> Result<(), A2aError>
    {
        task.push_text_artifact("result", "Response", format!("You said: {}", message.joined_text()));
        task.complete();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("My Agent", "1.0.0")
            .streaming(true)
            .build()
            .unwrap()
    }
}

#[turul_rt::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = turul_rt::net::Net::current()?.bind(([0, 0, 0, 0], 3000).into()).await?;
    let mut server = A2aServer::builder().executor(MyAgent).build()?.serve(listener)?;
    Err(server.failed().await.into())
}
```

The card's capability flags are enforced (A2A v1.0.1 §3.3.4): streaming,
push-notification configs and the extended agent card are refused unless
the card declares `streaming(true)`, `push_notifications(true)` or
`extended_agent_card(true)`. `AgentCardBuilder` leaves all three unset.

See [`crates/turul-a2a/README.md`](crates/turul-a2a/README.md) for storage wiring, durable streaming, and feature flags.

## Client

```rust
use std::sync::Arc;
use turul_a2a_client::prelude::*;
use turul_http::{TcpConnector, hyper::Client};
use turul_rt::net::Net;

let http = Client::builder().connector(TcpConnector::new(Net::current()?)).build()?;
let client = A2aClient::discover("http://localhost:3000", Arc::new(http)).await?;
let reply = client.send_message(MessageBuilder::new().text("hello")).await?;
```

See [`crates/turul-a2a-client/README.md`](crates/turul-a2a-client/README.md) for HTTPS, timeouts, streaming, push config, tenant routing and WebAssembly ([ADR-033](docs/adr/ADR-033-client-wasm32.md)).

## Moving from 0.2

| 0.2 | 0.3 |
|---|---|
| `#[tokio::main]` | `#[turul_rt::main]` (native) or `#[turul_rt::main(backend = "tokio")]`; `build()` needs a current `turul-rt` runtime |
| `.bind(addr)` on the builder, `server.run().await` | bind a listener, then `server.serve(listener)`; await `failed()` |
| `into_router()` and your own `axum` routes | `A2aServerBuilder::route(path, handler)` for your routes; `A2aServer::handler()` is a `turul_http::Handler` to wrap or host |
| `into_tonic_router()` | `grpc_router()?`, on the Tokio backend |
| no shutdown | `RunningA2aServer::shutdown().await` |
| `A2aClient::new(url)`, `discover(url)` | also take an `Arc<dyn HttpClient>`; see the [client README](crates/turul-a2a-client/README.md) |
| `push_delivery_store(store)` | `push_delivery_store(store, PushTransport::new(connector, tls_config)?)` |

`A2aServer::serve` returns at once; keep the returned value, because dropping it stops the
server. Handling signals is the application's: [`echo-agent`](examples/echo-agent/src/main.rs)
shuts down on Ctrl-C and SIGTERM and adds a `/health` route. The
[CHANGELOG](CHANGELOG.md) lists every breaking change.

## Storage

Four parity-tested backends. Pick one with a feature flag and pass the instance to `.storage()`:

| Backend | Feature | Notes |
|---|---|---|
| In-memory | `in-memory` (default) | Volatile, single-process. |
| SQLite | `sqlite` | File-backed, atomic task + event writes. |
| PostgreSQL | `postgres` | Multi-instance ready. |
| DynamoDB | `dynamodb` | TTL-aware, AWS deployments. |

## Auth

```rust
use turul_a2a_auth::{ApiKeyMiddleware, BearerMiddleware};

let auth = ApiKeyMiddleware::new(Arc::new(my_lookup), "X-API-Key");
// or: BearerMiddleware::new(jwt_validator);

A2aServer::builder().executor(MyAgent).middleware(Arc::new(auth)).build()?;
```

## Transports

| Transport | Default | Where to read |
|---|---|---|
| HTTP + JSON | yes | This crate. |
| JSON-RPC | yes | This crate (`POST /jsonrpc`, 11 methods). |
| SSE streaming | yes | This crate. |
| gRPC | feature `grpc` | [`crates/turul-a2a/README.md`](crates/turul-a2a/README.md#grpc) |
| AWS Lambda | separate crate | [`crates/turul-a2a-aws-lambda/README.md`](crates/turul-a2a-aws-lambda/README.md) |

## Interoperability

Verified against the official [Go A2A SDK](https://github.com/a2aproject/a2a-go) (v2, spec v1.0):

```bash
cd interop/go-sdk
TURUL_SERVER_URL=http://localhost:3000 go test -v
```

## Contributing

```bash
scripts/fetch-turul.sh   # once per checkout: turul-rt and turul-http into .turul/
cargo build --workspace
cargo test --workspace
cargo clippy --workspace -- -D warnings
cargo fmt --all -- --check
```

Architecture rationale lives under `docs/adr/`. Per-crate READMEs cover crate-local concerns.

## License

MIT OR Apache-2.0

## Brand artwork

Turul brand artwork is © 2026 Toast Technology Pty Ltd, all rights reserved,
and is excluded from the software licence. See the [artwork notice](docs/assets/turul/ARTWORK-NOTICE.md) and [master assets](https://github.com/aussierobots/turul-brand).

[Project icons and artwork](docs/assets/turul/README.md).
