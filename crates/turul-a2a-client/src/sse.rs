//! The event streams of A2A streaming responses: raw [`SseEvent`]s and typed [`StreamEvent`]s.

use futures::stream::{Stream, StreamExt};
use std::pin::Pin;
use std::task::{Context, Poll};

use turul_a2a_types::{Message, Task};
use turul_http::Body;
use turul_sse::{Decoder, EventReader};

use crate::A2aClientError;

/// A boxed event stream. It is `Send` on native targets, so it can be
/// moved across worker threads. On wasm the fetch body stream is
/// tied to the JS thread and is not `Send`.
#[cfg(not(target_arch = "wasm32"))]
type BoxedStream<T> = Pin<Box<dyn Stream<Item = Result<T, A2aClientError>> + Send>>;
#[cfg(target_arch = "wasm32")]
type BoxedStream<T> = Pin<Box<dyn Stream<Item = Result<T, A2aClientError>>>>;

/// A parsed SSE event from the server.
#[derive(Debug, Clone)]
pub struct SseEvent {
    /// SSE event ID: the last one the stream carried up to this event, if any.
    pub id: Option<String>,
    /// Parsed JSON data (from the event's `data:` lines).
    pub data: serde_json::Value,
}

/// Async stream of SSE events from a server response.
///
/// Keep-alive comments are skipped. An event whose data is not JSON is an error item, and the stream goes on after it.
/// A failure of the stream itself is its last item. An event that the end of the stream cuts off is not delivered.
pub struct SseStream {
    inner: BoxedStream<SseEvent>,
}

impl SseStream {
    /// Reads `body`, of which no single event may be larger than `limit` bytes.
    pub(crate) fn new(body: Body, limit: usize) -> Self {
        let reader = EventReader::with_decoder(body, Decoder::with_limit(limit));
        let events = futures::stream::unfold(reader, |mut reader| async move {
            loop {
                let item = match reader.next().await? {
                    Ok(event) if event.data.is_empty() => continue,
                    Ok(event) => serde_json::from_str(&event.data)
                        .map(|data| SseEvent { id: event.id, data })
                        .map_err(A2aClientError::from),
                    Err(error) => Err(error.into()),
                };
                return Some((item, reader));
            }
        });
        Self {
            inner: Box::pin(events),
        }
    }
}

impl Stream for SseStream {
    type Item = Result<SseEvent, A2aClientError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

// =========================================================
// Typed streaming events
// =========================================================

/// A typed streaming event from the server.
///
/// Replaces raw `serde_json::Value` navigation with concrete variants
/// matching the proto `StreamResponse` oneof.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum StreamEvent {
    /// Full task snapshot (first event in both send and subscribe streams).
    Task(Task),
    /// Direct message from the agent.
    Message(Message),
    /// Task status changed.
    StatusUpdate {
        /// Identifier of the task whose status changed.
        task_id: String,
        /// Identifier of the context the task belongs to.
        context_id: String,
        /// The new `TaskStatus` as raw proto JSON; `null` when the event omits it.
        status: serde_json::Value,
    },
    /// Artifact produced or updated.
    ArtifactUpdate {
        /// Identifier of the task that owns the artifact.
        task_id: String,
        /// Identifier of the context the task belongs to.
        context_id: String,
        /// The artifact (or artifact chunk) as raw proto JSON; `null` when the event omits it.
        artifact: serde_json::Value,
        /// Whether the parts extend the previously sent artifact with the same id; `false` when absent.
        append: bool,
        /// Whether this is the final chunk of the artifact; `false` when absent.
        last_chunk: bool,
    },
}

/// A typed SSE event with parsed event data.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TypedSseEvent {
    /// SSE event ID: the last one the stream carried up to this event, if any.
    pub id: Option<String>,
    /// Parsed and typed event data.
    pub event: StreamEvent,
}

/// Parse a raw `SseEvent` into a typed `TypedSseEvent`.
///
/// Inspects the JSON keys to determine the variant:
/// `task` → Task, `message` → Message, `statusUpdate` → StatusUpdate, `artifactUpdate` → ArtifactUpdate
fn parse_stream_event(raw: &SseEvent) -> Result<TypedSseEvent, A2aClientError> {
    let data = &raw.data;

    let event = if let Some(task_json) = data.get("task") {
        let proto: turul_a2a_proto::Task = serde_json::from_value(task_json.clone())
            .map_err(|e| A2aClientError::Conversion(format!("Invalid Task: {e}")))?;
        let task = Task::try_from(proto).map_err(|e| A2aClientError::Conversion(e.to_string()))?;
        StreamEvent::Task(task)
    } else if let Some(msg_json) = data.get("message") {
        let proto: turul_a2a_proto::Message = serde_json::from_value(msg_json.clone())
            .map_err(|e| A2aClientError::Conversion(format!("Invalid Message: {e}")))?;
        let msg =
            Message::try_from(proto).map_err(|e| A2aClientError::Conversion(e.to_string()))?;
        StreamEvent::Message(msg)
    } else if let Some(su) = data.get("statusUpdate") {
        StreamEvent::StatusUpdate {
            task_id: su
                .get("taskId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            context_id: su
                .get("contextId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            status: su.get("status").cloned().unwrap_or_default(),
        }
    } else if let Some(au) = data.get("artifactUpdate") {
        StreamEvent::ArtifactUpdate {
            task_id: au
                .get("taskId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            context_id: au
                .get("contextId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            artifact: au.get("artifact").cloned().unwrap_or_default(),
            append: au.get("append").and_then(|v| v.as_bool()).unwrap_or(false),
            last_chunk: au
                .get("lastChunk")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        }
    } else {
        return Err(A2aClientError::Conversion(format!(
            "Unknown stream event shape: {data}"
        )));
    };

    Ok(TypedSseEvent {
        id: raw.id.clone(),
        event,
    })
}

/// Async stream of typed SSE events.
///
/// Wraps `SseStream` and parses raw JSON events into typed `StreamEvent` variants.
pub struct TypedSseStream {
    inner: BoxedStream<TypedSseEvent>,
}

impl TypedSseStream {
    pub(crate) fn from_raw(raw: SseStream) -> Self {
        let typed = futures::stream::unfold(raw, |mut raw_stream| async move {
            match raw_stream.next().await? {
                Ok(raw_event) => {
                    let typed = parse_stream_event(&raw_event);
                    Some((typed, raw_stream))
                }
                Err(e) => Some((Err(e), raw_stream)),
            }
        });
        Self {
            inner: Box::pin(typed),
        }
    }
}

impl Stream for TypedSseStream {
    type Item = Result<TypedSseEvent, A2aClientError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    use serde_json::json;

    // Native callers move streams across worker threads.
    static_assertions::assert_impl_all!(SseStream: Send);
    static_assertions::assert_impl_all!(TypedSseStream: Send);

    /// Every item of a stream whose body arrives in `chunks`.
    fn read(chunks: &[&str]) -> Vec<Result<SseEvent, A2aClientError>> {
        let (sender, body) = Body::channel(chunks.len(), 4096);
        futures::executor::block_on(async {
            for chunk in chunks {
                sender.send(chunk.to_string().into()).await.unwrap();
            }
            drop(sender);
            SseStream::new(body, 1024).collect().await
        })
    }

    fn data(events: Vec<Result<SseEvent, A2aClientError>>) -> Vec<serde_json::Value> {
        events.into_iter().map(|e| e.unwrap().data).collect()
    }

    #[test]
    fn events_keep_their_id_and_json_data() {
        let events = read(&[
            "id: task-1:1\ndata: {\"task\":\ndata: {\"id\"",
            ":\"t-1\"}}\n\n",
        ]);
        let event = events[0].as_ref().unwrap();
        assert_eq!(event.id.as_deref(), Some("task-1:1"));
        assert_eq!(event.data, json!({"task": {"id": "t-1"}}));
    }

    #[test]
    fn keep_alives_are_skipped() {
        assert_eq!(
            data(read(&[":\n\ndata: 1\n\ndata:\n\n: ping\n\n"])),
            [json!(1)]
        );
    }

    #[test]
    fn invalid_json_is_an_error_item_and_the_stream_continues() {
        let events = read(&["data: nope\n\ndata: 2\n\n"]);
        assert!(matches!(events[0], Err(A2aClientError::Decode(_))));
        assert_eq!(events[1].as_ref().unwrap().data, json!(2));
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn an_event_cut_off_by_the_end_of_the_stream_is_not_delivered() {
        assert_eq!(data(read(&["data: 1\n\ndata: 2"])), [json!(1)]);
    }

    #[test]
    fn an_event_over_the_limit_is_the_last_item() {
        let large = format!("data: 1\n\ndata: \"{}\"\n\n", "x".repeat(1024));
        let events = read(&[&large[..9], &large[9..], "data: 3\n\n"]);
        assert_eq!(events[0].as_ref().unwrap().data, json!(1));
        assert!(matches!(events[1], Err(A2aClientError::Stream(_))));
        assert_eq!(events.len(), 2);
    }

    fn typed(data: serde_json::Value) -> Result<TypedSseEvent, A2aClientError> {
        parse_stream_event(&SseEvent { id: None, data })
    }

    #[test]
    fn stream_event_task() {
        let event = typed(json!({"task": {
            "id": "t-1",
            "contextId": "c-1",
            "status": {"state": "TASK_STATE_WORKING"}
        }}))
        .unwrap();
        match event.event {
            StreamEvent::Task(task) => assert_eq!(task.id(), "t-1"),
            other => panic!("expected Task, got {other:?}"),
        }
    }

    #[test]
    fn stream_event_message() {
        let event = typed(json!({"message": {
            "messageId": "m-1",
            "role": "ROLE_AGENT",
            "parts": [{"text": "hi"}]
        }}))
        .unwrap();
        match event.event {
            StreamEvent::Message(msg) => assert_eq!(msg.joined_text(), "hi"),
            other => panic!("expected Message, got {other:?}"),
        }
    }

    #[test]
    fn stream_event_status_update() {
        let event = typed(json!({"statusUpdate": {
            "taskId": "t-1",
            "contextId": "c-1",
            "status": {"state": "TASK_STATE_COMPLETED"}
        }}))
        .unwrap();
        match event.event {
            StreamEvent::StatusUpdate {
                task_id,
                context_id,
                status,
            } => {
                assert_eq!(task_id, "t-1");
                assert_eq!(context_id, "c-1");
                assert_eq!(status["state"], "TASK_STATE_COMPLETED");
            }
            other => panic!("expected StatusUpdate, got {other:?}"),
        }
    }

    #[test]
    fn stream_event_artifact_update_keeps_append_and_last_chunk() {
        let event = typed(json!({"artifactUpdate": {
            "taskId": "t-1",
            "contextId": "c-1",
            "artifact": {"artifactId": "a-1", "parts": [{"text": "x"}]},
            "append": true,
            "lastChunk": true
        }}))
        .unwrap();
        match event.event {
            StreamEvent::ArtifactUpdate {
                artifact,
                append,
                last_chunk,
                ..
            } => {
                assert_eq!(artifact["artifactId"], "a-1");
                assert!(append);
                assert!(last_chunk);
            }
            other => panic!("expected ArtifactUpdate, got {other:?}"),
        }

        // proto3 JSON omits false booleans: absent means false.
        let event = typed(json!({"artifactUpdate": {
            "taskId": "t-1",
            "contextId": "c-1",
            "artifact": {"artifactId": "a-1", "parts": []}
        }}))
        .unwrap();
        assert!(matches!(
            event.event,
            StreamEvent::ArtifactUpdate {
                append: false,
                last_chunk: false,
                ..
            }
        ));
    }

    #[test]
    fn stream_event_unknown_shape_is_an_error() {
        let err = typed(json!({"somethingElse": {}})).unwrap_err();
        assert!(matches!(err, A2aClientError::Conversion(_)), "got {err:?}");
    }
}
