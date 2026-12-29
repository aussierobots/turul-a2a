# turul-a2a-client

Independent, typed client library for the A2A Protocol v1.0.

This crate has no dependency on the server framework. It ships separately
so you can call any A2A v1.0 agent — built with `turul-a2a` or any other
compliant server.

## Features

- Discover agent cards via `/.well-known/agent-card.json`.
- Send messages (blocking and streaming SSE).
- Get, list, cancel, and subscribe to tasks.
- Push notification config CRUD.
- Tenant scoping, API-key and Bearer auth.
- Wrapper-first request/response types with typed streaming events.
- Optional gRPC transport via the `grpc` feature.
- Runs on `turul-rt`, on its native or its Tokio backend, and on `wasm32-unknown-unknown` (browser or Node).

## Quick start

```rust
use std::sync::Arc;
use turul_a2a_client::prelude::*;
use turul_http::{TcpConnector, hyper::Client};
use turul_rt::net::Net;

#[turul_rt::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let http = Client::builder().connector(TcpConnector::new(Net::current()?)).build()?;
    let client = A2aClient::discover("http://localhost:3000", Arc::new(http)).await?;
    let reply = client.send_message(MessageBuilder::new().text("hello")).await?;
    if let Some(task) = reply.task() {
        println!("{}", artifact_text(task));
    }
    Ok(())
}
```

`discover` performs `GET /.well-known/agent-card.json` and caches the
agent card. Skip discovery with `A2aClient::new(base_url, http)` if you
already know the routes.

## Transport

The application gives the client its `HttpClient`. `turul_http::hyper::Client` is the one for native targets. Clients
that share one `Arc` share its connections, so make one and clone the `Arc` for each agent.

For `https`, give it a TLS connector. This one trusts what the operating system trusts, with `turul-http`'s `tls`
feature, `rustls` and `rustls-platform-verifier`:

```rust
use rustls_platform_verifier::BuilderVerifierExt;
use turul_http::tls::TlsConnector;

let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
let tls = rustls::ClientConfig::builder_with_provider(provider)
    .with_safe_default_protocol_versions()?
    .with_platform_verifier()?
    .with_no_client_auth();
let http = Client::builder().connector(TlsConnector::new(Net::current()?, Arc::new(tls))?).build()?;
```

- Make the client on a `turul-rt` runtime. A plain Tokio runtime is not enough. A call from a task with no current
  runtime, such as one started with `tokio::spawn`, is timed on the runtime the client was made on.
- `with_timeout` bounds a call, 60 seconds by default: a unary one to the end of its response, a streaming one to its
  response head.
- Nothing bounds the gap between two events of a stream, and `turul-http` sets no TCP keepalive, so a connection that
  dies silently leaves the stream waiting. Put your own timeout around `next()` if that matters.
- Credentials in the base URL are refused; set them with `with_auth`.
- `with_max_response_bytes` bounds a response, or one event of a stream, 64 MiB by default.
- `turul_http::hyper::Client` speaks HTTP/1.1, follows no redirects and reads no proxy variables. An application that
  needs more implements `HttpClient` over a client that has it.

## WebAssembly

The HTTP+JSON client builds for `wasm32-unknown-unknown` and sends requests through the host's `fetch`, so it needs a
JavaScript host (a browser or Node). Keep the runtime for as long as the client is used, and make it the default, so
that timeouts work in code the host calls:

```rust
let runtime = turul_rt::Runtime::builder().build()?;
turul_rt::RuntimeHandle::set_default(runtime.handle()).ok();
let http = Arc::new(turul_http::fetch::FetchClient::new(runtime.handle()));
```

- `SseStream` and `TypedSseStream` are not `Send` on wasm.
- The `grpc` feature is native-only and fails to compile on wasm.
- In a browser, a server on another origin must send CORS headers, and
  `fetch` follows redirects itself.

`tests/wasm.rs` runs discovery, a blocking send and a streaming send under
Node against `post-task-hook-agent` (see the file for the command).

## Streaming

```rust
use futures::StreamExt;

let mut stream = client
    .send_streaming_message(MessageBuilder::new().text("stream this"))
    .await?;

while let Some(event) = stream.next().await {
    let event = event?;
    println!("event: {:?}", event);
}
```

A keep-alive is skipped. An event cut off by the end of the stream is not delivered.

`subscribe_to_task(task_id)` reattaches to an existing non-terminal task
and replays missed events from the durable event store. Subscribing to
an already-terminal task returns `UnsupportedOperationError`; use
`get_task` for the final state.

## Push notification config

Register a webhook against an existing task — the 80% case takes two
inputs, no proto types in sight:

```rust
let task_id = response.task.unwrap().id;
client
    .create_push_config(
        &task_id,
        "https://my-webhook.example/a2a-callback",
        "shared-secret-token",
    )
    .await?;
```

For inline registration on the same `send_message` call (server assigns
the task id during atomic creation), use the `MessageBuilder` helper:

```rust
let request = MessageBuilder::new()
    .text("hello")
    .inline_push_config(
        "https://my-webhook.example/a2a-callback",
        "shared-secret-token",
    )
    .build();
client.send_message(request).await?;
```

For configs that need HTTP `Authorization` headers on the webhook
delivery, build a `PushConfig` and use `create_push_config_with`:

```rust
use turul_a2a_types::{PushAuth, PushConfigBuilder};

let cfg = PushConfigBuilder::new("https://my-webhook.example/a2a-callback", "secret")
    .authentication(PushAuth::new("Bearer", "eyJ..."))
    .build();

client.create_push_config_with(&task_id, cfg).await?;
```

The server delivers a POST to the registered URL when the task reaches
a terminal state, with the token echoed in the
`X-Turul-Push-Token` header so the receiver can validate the call.

## Auth

```rust
use turul_a2a_client::{A2aClient, ClientAuth};

// API key (the header name is server-configured; default `X-API-Key`).
let client = A2aClient::new("http://agent.example", http)
    .with_auth(ClientAuth::ApiKey {
        header: "X-API-Key".into(),
        key: "my-key".into(),
    });

// Bearer JWT.
let client = A2aClient::new("http://agent.example", http)
    .with_auth(ClientAuth::Bearer("eyJ...".into()));
```

## Tenant scoping

Multi-tenant agents route per-tenant via path prefix
(`/{tenant}/message:send`). Set the tenant once on the client:

```rust
let client = A2aClient::new("http://agent.example", http).with_tenant("acme");
```

All subsequent calls automatically include the tenant prefix.

## Errors

All client methods return `Result<T, A2aClientError>`. Common variants:

| Variant | Cause |
|---|---|
| `Http { status, message }` | Non-2xx HTTP response without an A2A error envelope. |
| `A2aError { status, message, reason }` | A2A-typed error (`TaskNotFound`, `TaskNotCancelable`, `UnsupportedOperation`, …) with the `ErrorInfo.reason` from the server. Use `.reason()` to read it. |
| `Request(_)` | The request could not be sent or its response not be read: no connection, the timeout, a body over the limit. |
| `Decode(_)` | A response or a stream event is not the JSON that was expected. |
| `Conversion(_)` | Proto → wrapper type conversion failed. |
| `Stream(_)` | The event stream could not be read on. |

`A2aClientError` is `#[non_exhaustive]`. With the `grpc` feature it
also carries `Grpc` and `GrpcTransport` variants.

## Examples

- `examples/echo-agent` — round-trip a message, blocking.
- `examples/conversation-agent` — multi-turn refinement with `referenceTaskIds`.
- `examples/interrupting-agent` — pause + resume via `INPUT_REQUIRED`.
- `examples/callback-agent` — register a push-notification webhook.
- `examples/grpc-agent` — gRPC transport (`--features grpc`).

See the [workspace README](../../README.md) for the project overview
and crate map.

## License

Licensed under either [MIT](../../LICENSE-MIT) or
[Apache 2.0](../../LICENSE-APACHE) at your option.
