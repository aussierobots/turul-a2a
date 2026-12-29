//! The server `a2a-load` measures: an in-memory agent whose first word says what to do.
//!
//! - `echo TEXT` completes at once with TEXT as its artifact.
//! - `stream TEXT` emits sixteen artifacts, `TEXT-0` to `TEXT-15`, and completes.
//! - `wait` waits to be cancelled.
//! - `tick N` waits two seconds, emits an artifact every 10 ms, N in all, each with its number and the time, and completes.

use std::time::{Duration, SystemTime, UNIX_EPOCH};
use turul_rt::RuntimeHandle;
use turul_rt::net::Net;

use async_trait::async_trait;
use turul_a2a::prelude::*;
use turul_a2a_types::{Artifact, Part};

const CHUNKS: usize = 16;

struct Bench;

fn artifact(id: usize, text: String) -> Artifact {
    Artifact::new(format!("a-{id}"), vec![Part::text(text)])
}

#[async_trait]
impl AgentExecutor for Bench {
    async fn execute(
        &self,
        _task: &mut Task,
        message: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        let text = message.joined_text();
        let (what, rest) = text.split_once(' ').unwrap_or((&text, ""));
        match what {
            "echo" => {
                ctx.events
                    .emit_artifact(artifact(0, rest.to_owned()), false, true)
                    .await?;
            }
            "stream" => {
                for i in 0..CHUNKS {
                    ctx.events
                        .emit_artifact(artifact(i, format!("{rest}-{i}")), false, true)
                        .await?;
                }
            }
            "wait" => {
                ctx.cancellation.cancelled().await;
                ctx.events.cancelled(None).await?;
                return Ok(());
            }
            "tick" => {
                let ticks = rest
                    .parse::<usize>()
                    .map_err(|e| A2aError::InvalidRequest {
                        message: e.to_string(),
                    })?;
                let runtime = RuntimeHandle::current();
                let first = runtime.now() + Duration::from_secs(2);
                for i in 0..ticks {
                    runtime
                        .sleep_until(first + Duration::from_millis(10) * i as u32)
                        .await;
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|e| A2aError::Internal(e.to_string()))?;
                    ctx.events
                        .emit_artifact(artifact(i, format!("{i}:{}", now.as_micros())), false, true)
                        .await?;
                }
            }
            _ => {
                return Err(A2aError::InvalidRequest {
                    message: format!("unknown request: {text}"),
                });
            }
        }
        ctx.events.complete(None).await?;
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        AgentCardBuilder::new("bench", "0.0.0")
            .description("Serves the load harness")
            .url("http://127.0.0.1", "JSONRPC", "1.0")
            .streaming(true)
            .default_input_modes(vec!["text/plain"])
            .default_output_modes(vec!["text/plain"])
            .build()
            .expect("a valid card")
    }
}

#[cfg_attr(feature = "native", turul_rt::main)]
#[cfg_attr(not(feature = "native"), turul_rt::main(backend = "tokio"))]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = Net::current()?.bind(([127, 0, 0, 1], 0).into()).await?;
    let mut server = A2aServer::builder()
        .executor(Bench)
        .build()?
        .serve(listener)?;
    println!("listening {}", server.local_addr());
    Err(server.failed().await.into())
}
