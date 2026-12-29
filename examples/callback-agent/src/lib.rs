//! Callback Agent library — shared between `src/main.rs` (runnable
//! binary) and `tests/smoke.rs` (in-process end-to-end test).
//!
//! Demonstrates the A2A push-notification contract:
//!
//! 1. Caller registers a `TaskPushNotificationConfig` — webhook URL
//!    plus a shared secret `token` — against a task id.
//! 2. When the task reaches a terminal state, the framework POSTs a
//!    `StreamResponse` — `{"task": <terminal Task>}`, Content-Type
//!    `application/a2a+json` — to that URL with the `token` echoed in
//!    the `X-Turul-Push-Token` header. The A2A spec names no header
//!    for the token, so this one is turul-specific.
//! 3. The receiver validates the header matches the token it
//!    registered. A mismatch means the call isn't ours — reject.
//!
//! The `CallbackExecutor` below is a deliberately slow echo: sleep
//! for `delay_ms`, append one artifact with the echoed text, then
//! commit `Completed`. The sleep lets the caller race a push-config
//! registration in before terminal fires (configs registered *after*
//! terminal are not retroactively delivered).

use std::sync::Arc;
use std::time::Duration;
use turul_rt::RuntimeHandle;

use async_trait::async_trait;
use tokio::sync::mpsc;
use turul_a2a::card_builder::{AgentCardBuilder, AgentSkillBuilder};
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a_types::{Artifact, Message, Part, Task};
use turul_http::{Body, HeaderMap, Method, Request, RequestContext, Response, StatusCode, hyper};
use turul_rt::net::TcpListener;

/// Header the framework uses to echo the `TaskPushNotificationConfig.token`
/// back to the receiver.
pub const TOKEN_HEADER: &str = "X-Turul-Push-Token";

/// Header carrying the task's event sequence (monotonic per task).
pub const EVENT_SEQUENCE_HEADER: &str = "X-Turul-Event-Sequence";

/// Executor: echoes the caller's text, sleeps `delay_ms`, then commits
/// terminal Completed. Slow on purpose so the caller can register a
/// push config between `send` and terminal.
pub struct CallbackExecutor {
    pub delay_ms: u64,
}

#[async_trait]
impl AgentExecutor for CallbackExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        message: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let echoed = message.text_parts().join(" ");
        let reply = if echoed.is_empty() {
            "no input".to_string()
        } else {
            format!("echo: {echoed}")
        };

        if self.delay_ms > 0 {
            let runtime = RuntimeHandle::current();
            runtime
                .sleep_until(runtime.now() + Duration::from_millis(self.delay_ms))
                .await;
        }
        if ctx.cancellation.is_cancelled() {
            ctx.events
                .cancelled(Some("client cancelled before completion".into()))
                .await?;
            return Ok(());
        }

        let artifact = Artifact::new("callback-result", vec![Part::text(reply)]);
        ctx.events.emit_artifact(artifact, false, true).await?;
        ctx.events.complete(None).await?;
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("Callback Agent", "0.1.0")
            .description("Fires a webhook callback when a task terminates")
            .url("http://localhost:3003/jsonrpc", "JSONRPC", "1.0")
            .provider("Example Org", "https://example.com")
            .push_notifications(true)
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .skill(
                AgentSkillBuilder::new(
                    "callback",
                    "Callback",
                    "Echoes the input with a delay; fires a push callback on completion",
                )
                .tags(vec!["push", "callback", "demo"])
                .examples(vec!["hello"])
                .build(),
            )
            .build()
            .expect("Callback agent card should be valid")
    }
}

/// A single webhook call observed by the receiver. `body` is the raw
/// JSON the framework POSTed: a `StreamResponse` whose `task` member
/// is the terminal `Task`.
#[derive(Debug, Clone)]
pub struct ReceivedWebhook {
    pub token_header: Option<String>,
    pub event_sequence_header: Option<String>,
    pub content_type_header: Option<String>,
    pub body: serde_json::Value,
}

struct ReceiverState {
    tx: mpsc::UnboundedSender<ReceivedWebhook>,
    expected_token: String,
}

async fn webhook_handler(
    state: &ReceiverState,
    headers: &HeaderMap,
    body: String,
) -> (StatusCode, &'static str) {
    let token_header = headers
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let event_sequence_header = headers
        .get(EVENT_SEQUENCE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_type_header = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // Validate the shared-secret token. In production this is the
    // primary defence against forged webhooks from arbitrary
    // internet callers — reject anything that doesn't match.
    if token_header.as_deref() != Some(state.expected_token.as_str()) {
        let _ = state.tx.send(ReceivedWebhook {
            token_header,
            event_sequence_header,
            content_type_header,
            body: serde_json::json!({"_rejected_reason": "token mismatch"}),
        });
        return (StatusCode::UNAUTHORIZED, "invalid push token");
    }

    let parsed: serde_json::Value =
        serde_json::from_str(&body).unwrap_or(serde_json::Value::String(body));
    let _ = state.tx.send(ReceivedWebhook {
        token_header,
        event_sequence_header,
        content_type_header,
        body: parsed,
    });
    (StatusCode::OK, "ok")
}

/// Serve an HTTP webhook receiver at `POST /webhook` on the given
/// listener. Every received call is forwarded on `tx` (so callers —
/// binary or test — can drain them however they like). Dropping the
/// returned server closes the listener.
///
/// Token validation is enforced: calls whose `X-Turul-Push-Token`
/// header does not match `expected_token` are rejected with 401 and
/// surfaced with a `_rejected_reason` marker in `body`.
///
/// # Errors
///
/// Returns an error if the server cannot be started on the listener.
pub fn spawn_webhook_receiver(
    listener: TcpListener,
    tx: mpsc::UnboundedSender<ReceivedWebhook>,
    expected_token: impl Into<String>,
) -> std::io::Result<hyper::Server> {
    let state = Arc::new(ReceiverState {
        tx,
        expected_token: expected_token.into(),
    });
    let handler = move |request: Request<Body>, _cx: RequestContext| {
        let state = state.clone();
        async move {
            let (status, text) = if request.uri().path() != "/webhook" {
                (StatusCode::NOT_FOUND, "no such path")
            } else if request.method() != Method::POST {
                (StatusCode::METHOD_NOT_ALLOWED, "POST only")
            } else {
                let (parts, body) = request.into_parts();
                match body.collect(1024 * 1024).await {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        webhook_handler(&state, &parts.headers, text).await
                    }
                    Err(_) => (StatusCode::BAD_REQUEST, "unreadable body"),
                }
            };
            let mut response = Response::new(Body::from(text));
            *response.status_mut() = status;
            response
        }
    };
    hyper::Server::builder()
        .listener(listener)
        .handler(handler)
        .build()
}
