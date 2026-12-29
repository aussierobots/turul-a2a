//! Echo Agent — minimal A2A agent that echoes messages back.
//!
//! Run: cargo run -p echo-agent
//! Test: curl -X POST http://localhost:3000/message:send \
//!         -H 'Content-Type: application/json' \
//!         -H 'a2a-version: 1.0' \
//!         -d '{"message":{"messageId":"1","role":"ROLE_USER","parts":[{"text":"hello"}]}}'

use std::pin::pin;

use futures::future::{Either, select};
use turul_a2a::A2aServer;
use turul_a2a::card_builder::{AgentCardBuilder, AgentSkillBuilder};
use turul_a2a::error::A2aError;
use turul_a2a::executor::AgentExecutor;
use turul_a2a_types::{Message, Task};
use turul_http::{Body, Request, RequestContext, Response};
use turul_rt::net::Net;
use turul_rt_core::CancellationToken;

struct EchoExecutor;

#[async_trait::async_trait]
impl AgentExecutor for EchoExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        message: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), A2aError> {
        // Echo the user's text parts back as an artifact
        let parts = message.text_parts();
        let echo_text = format!("Echo: {}", parts.join(" "));

        task.push_text_artifact(uuid::Uuid::now_v7().to_string(), "Echo Response", echo_text);
        task.complete();
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("Echo Agent", "0.1.0")
            .description("Echoes user messages back as artifacts")
            .url("http://localhost:3000/jsonrpc", "JSONRPC", "1.0")
            .provider("Example Org", "https://example.com")
            .streaming(true)
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .skill(
                AgentSkillBuilder::new("echo", "Echo", "Echoes any text input back")
                    .tags(vec!["echo", "test"])
                    .examples(vec!["Say hello"])
                    .build(),
            )
            .build()
            .expect("Echo agent card should be valid")
    }
}

/// A route beside the protocol's: no `a2a-version` header and no authentication.
async fn health(_request: Request<Body>, _cx: RequestContext) -> Response<Body> {
    Response::new(Body::from("ok"))
}

fn server() -> Result<A2aServer, A2aError> {
    A2aServer::builder()
        .executor(EchoExecutor)
        .route("/health", health)
        .build()
}

#[turul_rt::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let server = server()?;
    let listener = Net::current()?.bind(([0, 0, 0, 0], 3000).into()).await?;
    let mut server = server.serve(listener)?;

    println!("Echo Agent listening on http://0.0.0.0:3000");
    println!("Agent card: http://localhost:3000/.well-known/agent-card.json");
    println!();
    println!("Try: curl -X POST http://localhost:3000/message:send \\");
    println!("  -H 'Content-Type: application/json' \\");
    println!("  -H 'a2a-version: 1.0' \\");
    println!(
        "  -d '{{\"message\":{{\"messageId\":\"1\",\"role\":\"ROLE_USER\",\"parts\":[{{\"text\":\"hello\"}}]}}}}'"
    );

    // Ctrl-C or SIGTERM: finish what is running, then exit.
    let stop = CancellationToken::new();
    let signal = stop.clone();
    ctrlc::set_handler(move || signal.cancel())?;
    let stopped = pin!(stop.cancelled());
    let failed = match select(stopped, pin!(server.failed())).await {
        Either::Left(_) => None,
        Either::Right((error, _)) => Some(error),
    };
    match failed {
        Some(error) => Err(error.into()),
        None => {
            server.shutdown().await;
            Ok(())
        }
    }
}

/// In-process tests: the same server `main` runs, driven through its
/// router without binding a socket.
#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use turul_http::{Body, Handler as _};

    async fn call(req: turul_http::Request<Body>) -> (u16, Value) {
        // What the host of a request lends the handler.
        let scope = turul_rt_core::RuntimeHandle::current().scope();
        let cx = turul_http::RequestContext::new(
            turul_http::RequestId(1),
            scope.handle(),
            Default::default(),
            None,
            None,
        );
        let server = super::server().unwrap();
        let resp = server.handler().handle(req, cx).await;
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect(usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[turul_rt::test(runtime = turul_rt_native::Runtime)]
    async fn send_echoes_text_as_artifact_and_completes() {
        let body = json!({
            "message": {"messageId": "m-1", "role": "ROLE_USER", "parts": [{"text": "hello"}]}
        });
        let (status, resp) = call(
            turul_http::Request::post("/message:send")
                .header("content-type", "application/json")
                .header("a2a-version", "1.0")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(resp["task"]["status"]["state"], "TASK_STATE_COMPLETED");
        assert_eq!(
            resp["task"]["artifacts"][0]["parts"][0]["text"],
            "Echo: hello"
        );
    }

    #[turul_rt::test(runtime = turul_rt_native::Runtime)]
    async fn health_needs_no_version_header() {
        let scope = turul_rt_core::RuntimeHandle::current().scope();
        let cx = turul_http::RequestContext::new(
            turul_http::RequestId(1),
            scope.handle(),
            Default::default(),
            None,
            None,
        );
        let request = turul_http::Request::get("/health")
            .body(Body::empty())
            .unwrap();
        let server = super::server().unwrap();
        let response = server.handler().handle(request, cx).await;
        assert_eq!(response.status().as_u16(), 200);
    }

    #[turul_rt::test(runtime = turul_rt_native::Runtime)]
    async fn agent_card_advertises_echo_skill() {
        let (status, card) = call(
            turul_http::Request::get("/.well-known/agent-card.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(card["name"], "Echo Agent");
        assert_eq!(card["skills"][0]["id"], "echo");
    }
}
