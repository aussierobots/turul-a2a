//! gRPC Agent — tonic server binary that exposes the full A2A
//! `lf.a2a.v1.A2AService` surface over gRPC.
//!
//! Run: `cargo run -p grpc-agent --bin grpc-agent`
//!
//! The companion `grpc-client` binary in the same crate demonstrates
//! the ergonomic `turul_a2a_client::grpc::A2aGrpcClient` verbs against
//! this server. See README.md for the full flow.

use std::time::Duration;

use async_trait::async_trait;
use turul_a2a::A2aServer;
use turul_a2a::card_builder::{AgentCardBuilder, AgentSkillBuilder};
use turul_a2a::error::A2aError;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::storage::InMemoryA2aStorage;
use turul_a2a_types::{Artifact, Message, Part, Task};

/// Default gRPC port. Chosen to not collide with the other examples
/// (echo=3000, auth=3001, streaming=3002, callback=3003/3004).
const GRPC_PORT: u16 = 3005;

/// Executor that emits two artifact chunks then completes. Slow enough
/// (50 ms between chunks) for the `grpc-client --stream` flow to show
/// chunking visibly.
struct GrpcEchoExecutor;

#[async_trait]
impl AgentExecutor for GrpcEchoExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        message: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let input = message.text_parts().join(" ");
        let reply = if input.is_empty() {
            "hello from grpc".to_string()
        } else {
            format!("echo: {input}")
        };

        // Chunk #1 (append=false creates the artifact), last_chunk=false
        let first = reply.chars().take(reply.len() / 2).collect::<String>();
        let artifact = Artifact::new("grpc-out", vec![Part::text(first)]);
        ctx.events.emit_artifact(artifact, false, false).await?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        // Chunk #2 (append=true continues the same artifact), last_chunk=true
        let rest = reply.chars().skip(reply.len() / 2).collect::<String>();
        let artifact = Artifact::new("grpc-out", vec![Part::text(rest)]);
        ctx.events.emit_artifact(artifact, true, true).await?;

        ctx.events.complete(None).await?;
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("gRPC Echo Agent", "0.1.0")
            .description("A2A v1.0 agent exposed over gRPC")
            .url(format!("grpc://127.0.0.1:{GRPC_PORT}"), "GRPC", "1.0")
            .provider("Example Org", "https://example.com")
            .streaming(true)
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .skill(
                AgentSkillBuilder::new(
                    "echo",
                    "Echo",
                    "Echoes back the caller's text in two streamed chunks",
                )
                .tags(vec!["grpc", "echo", "streaming"])
                .examples(vec!["hello world"])
                .build(),
            )
            .build()
            .expect("agent card")
    }
}

fn server() -> Result<A2aServer, A2aError> {
    A2aServer::builder()
        .executor(GrpcEchoExecutor)
        .storage(InMemoryA2aStorage::new())
        // `bind` is unused when we construct the tonic router ourselves,
        // but the builder requires a value to satisfy validation.
        .bind(([127, 0, 0, 1], GRPC_PORT))
        .build()
}

#[turul_rt::main(backend = "tokio")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let addr = format!("127.0.0.1:{GRPC_PORT}").parse()?;

    let router = server()?.into_tonic_router();

    println!("gRPC A2A agent listening on {addr}");
    println!();
    println!("Try the companion client:");
    println!("  cargo run -p grpc-agent --bin grpc-client -- send   \"hello world\"");
    println!("  cargo run -p grpc-agent --bin grpc-client -- stream \"stream this\"");
    println!("  cargo run -p grpc-agent --bin grpc-client -- list");
    println!();
    // The `grpc-reflection` feature only pulls in `tonic-reflection`
    // as a dep; the framework's `make_grpc_router` does not currently
    // register the reflection service. Point grpcurl at the vendored
    // proto via import-path instead:
    println!("Or use grpcurl with the vendored proto:");
    println!(
        "  grpcurl -plaintext -import-path $(git rev-parse --show-toplevel)/proto -proto a2a.proto \\"
    );
    // Every A2AService call must carry `a2a-version` metadata.
    println!("    -H 'a2a-version: 1.0' 127.0.0.1:{GRPC_PORT} lf.a2a.v1.A2AService/ListTasks");

    router.serve(addr).await?;
    Ok(())
}

/// In-process tests: the same tonic router `main` serves, on an
/// OS-assigned loopback port, driven by the framework's gRPC client.
#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use tokio_stream::wrappers::TcpListenerStream;
    use turul_a2a_client::grpc::A2aGrpcClient;
    use turul_a2a_proto as pb;

    async fn client() -> A2aGrpcClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = super::server().unwrap().into_tonic_router();
        tokio::spawn(async move {
            let _ = router
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await;
        });
        A2aGrpcClient::connect(format!("http://{addr}"))
            .await
            .expect("connect")
    }

    fn message(text: &str) -> pb::Message {
        pb::Message {
            message_id: uuid::Uuid::now_v7().to_string(),
            role: pb::Role::User.into(),
            parts: vec![pb::Part {
                content: Some(pb::part::Content::Text(text.into())),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn text_of(artifact: &pb::Artifact) -> String {
        artifact
            .parts
            .iter()
            .filter_map(|p| match &p.content {
                Some(pb::part::Content::Text(t)) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn send_completes_with_the_echo_in_one_artifact() {
        let mut client = client().await;
        let resp = client.send_message(message("hello world")).await.unwrap();
        let Some(pb::send_message_response::Payload::Task(task)) = resp.payload else {
            panic!("expected a Task payload: {resp:?}");
        };
        assert_eq!(task.status.unwrap().state, pb::TaskState::Completed as i32);
        assert_eq!(task.artifacts.len(), 1);
        assert_eq!(text_of(&task.artifacts[0]), "echo: hello world");
    }

    /// The stream opens with the Task, then the two chunks of one
    /// artifact (the second appends and is the last chunk), then the
    /// terminal status.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn stream_opens_with_task_then_two_chunks_then_completed() {
        let mut client = client().await;
        let mut stream = client
            .send_streaming_message(message("hello world"))
            .await
            .unwrap();
        let mut payloads = Vec::new();
        while let Some(item) = stream.next().await {
            payloads.push(item.unwrap().payload.expect("payload"));
        }

        assert!(
            matches!(
                payloads.first(),
                Some(pb::stream_response::Payload::Task(_))
            ),
            "{payloads:?}"
        );
        let chunks: Vec<&pb::TaskArtifactUpdateEvent> = payloads
            .iter()
            .filter_map(|p| match p {
                pb::stream_response::Payload::ArtifactUpdate(a) => Some(a),
                _ => None,
            })
            .collect();
        assert_eq!(chunks.len(), 2, "{payloads:?}");
        assert!(!chunks[0].append && !chunks[0].last_chunk);
        assert!(chunks[1].append && chunks[1].last_chunk);
        let joined: String = chunks
            .iter()
            .map(|c| text_of(c.artifact.as_ref().unwrap()))
            .collect();
        assert_eq!(joined, "echo: hello world");
        match payloads.last() {
            Some(pb::stream_response::Payload::StatusUpdate(s)) => assert_eq!(
                s.status.as_ref().unwrap().state,
                pb::TaskState::Completed as i32
            ),
            other => panic!("expected terminal status last, got {other:?}"),
        }
    }
}
