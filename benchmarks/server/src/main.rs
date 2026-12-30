//! The server `a2a-load` measures: an in-memory agent whose first word says what to do.
//!
//! - `echo TEXT` completes at once with TEXT as its artifact.
//! - `stream TEXT` emits sixteen artifacts, `TEXT-0` to `TEXT-15`, and completes.
//! - `wait` waits to be cancelled.
//! - `tick N` waits two seconds, emits an artifact every 10 ms, N in all, each with its number and the time, and completes.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use turul_rt::RuntimeHandle;
use turul_rt::net::Net;

use async_trait::async_trait;
use turul_a2a::prelude::*;
use turul_a2a::storage::{
    A2aEventStore, A2aTaskStorage, InMemoryA2aStorage, RetentionConfig, TaskFilter,
};
use turul_a2a_types::{Artifact, Part};
use turul_http::{Body, Request, RequestContext, Response};

const CHUNKS: usize = 16;

struct Bench {
    /// The task the load's status probe reads, which a bounded store must not expire.
    probed: Arc<OnceLock<String>>,
}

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
                if rest == "shared" {
                    let _ = self.probed.set(ctx.task_id.clone());
                }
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

/// The tasks the store holds, and the events of one of them.
async fn holding(store: &InMemoryA2aStorage) -> String {
    let filter = TaskFilter {
        tenant: Some(String::new()),
        owner: Some("anonymous".into()),
        page_size: Some(1),
        ..Default::default()
    };
    let Ok(page) = store.list_tasks(filter).await else {
        return "unknown".into();
    };
    let events = match page.tasks.first() {
        Some(task) => store
            .get_events_after("", task.id(), 0)
            .await
            .map_or(0, |events| events.len()),
        None => 0,
    };
    format!("tasks={} events_per_task={events}", page.total_size)
}

#[cfg_attr(feature = "native", turul_rt::main)]
#[cfg_attr(not(feature = "native"), turul_rt::main(backend = "tokio"))]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = Net::current()?.bind(([127, 0, 0, 1], 0).into()).await?;
    // `A2A_BENCH_TTL_SECS` expires finished tasks and old events, to bound what the store holds.
    let ttl = match std::env::var("A2A_BENCH_TTL_SECS") {
        Ok(seconds) => seconds.parse::<u64>()?,
        Err(_) => 0,
    };
    let storage = InMemoryA2aStorage::new().with_retention(RetentionConfig::new(ttl, ttl));
    let held = storage.clone();
    let probed = Arc::new(OnceLock::<String>::new());
    if ttl > 0 {
        // Written again well inside the TTL, so it never comes of age.
        let (store, probed) = (storage.clone(), Arc::clone(&probed));
        RuntimeHandle::current().spawn(async move {
            let runtime = RuntimeHandle::current();
            loop {
                runtime
                    .sleep_until(runtime.now() + Duration::from_millis(250))
                    .await;
                if let Some(id) = probed.get()
                    && let Ok(Some(task)) = store.get_task("", id, "anonymous", None).await
                {
                    let _ = store.update_task("", "anonymous", task).await;
                }
            }
        });
    }
    let mut builder = A2aServer::builder()
        .executor(Bench {
            probed: Arc::clone(&probed),
        })
        .storage(storage)
        .route("/held", move |_: Request<Body>, _: RequestContext| {
            let store = held.clone();
            async move { Response::new(Body::from(holding(&store).await)) }
        });
    if ttl > 0 {
        builder = builder.maintenance(Duration::from_millis(250));
    }
    let mut server = builder.build()?.serve(listener)?;
    println!("listening {}", server.local_addr());
    Err(server.failed().await.into())
}
