//! SSE streaming infrastructure for A2A task events.
//!
//! The durable event store (`A2aEventStore`) is the source of truth for events.
//! The `TaskEventBroker` is a wake-up signal only — it notifies same-instance
//! subscribers that new data is available in the store. Subscribers always
//! re-read from the store; the broker carries no event data or sequences.
//!
//! Used by `POST /message:stream` and `GET /tasks/{id}:subscribe`.

pub(crate) mod task_stream;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use event_listener::Event;
use turul_a2a_types::{TaskState, TaskStatus};

/// A single streaming event (persisted in the durable event store).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum StreamEvent {
    /// Task status changed.
    StatusUpdate {
        /// Payload of the status change.
        #[serde(rename = "statusUpdate")]
        status_update: StatusUpdatePayload,
    },
    /// Artifact produced or updated.
    ArtifactUpdate {
        /// Payload of the artifact chunk.
        #[serde(rename = "artifactUpdate")]
        artifact_update: ArtifactUpdatePayload,
    },
}

impl StreamEvent {
    /// The task state a status update carries; `None` for artifact
    /// updates or a status that does not decode.
    pub fn task_state(&self) -> Option<TaskState> {
        match self {
            StreamEvent::StatusUpdate { status_update } => {
                serde_json::from_value::<TaskStatus>(status_update.status.clone())
                    .ok()?
                    .state()
                    .ok()
            }
            StreamEvent::ArtifactUpdate { .. } => None,
        }
    }

    /// Check if this event represents a terminal task state.
    pub fn is_terminal(&self) -> bool {
        self.task_state()
            .is_some_and(turul_a2a_types::state_machine::is_terminal)
    }
}

/// Payload of [`StreamEvent::StatusUpdate`]: the task's new status as proto JSON.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StatusUpdatePayload {
    /// Task whose status changed.
    #[serde(rename = "taskId")]
    pub task_id: String,
    /// Context the task belongs to.
    #[serde(rename = "contextId")]
    pub context_id: String,
    /// The new `TaskStatus` as proto JSON.
    pub status: serde_json::Value,
}

/// Payload of [`StreamEvent::ArtifactUpdate`]: an artifact chunk as proto JSON.
///
/// `append` extends an existing artifact's parts instead of replacing it, and
/// `last_chunk` marks the final chunk.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ArtifactUpdatePayload {
    /// Task the artifact belongs to.
    #[serde(rename = "taskId")]
    pub task_id: String,
    /// Context the task belongs to.
    #[serde(rename = "contextId")]
    pub context_id: String,
    /// The `Artifact` chunk as proto JSON.
    pub artifact: serde_json::Value,
    /// Whether the chunk extends the existing artifact's parts instead of replacing it.
    pub append: bool,
    /// Whether this is the final chunk of the artifact.
    #[serde(rename = "lastChunk")]
    pub last_chunk: bool,
}

/// Wake-up signal broker for streaming subscribers.
///
/// The broker does NOT carry event data or sequence numbers — it only
/// tells subscribers "new data is available in the store, re-read now."
/// Notifications a subscriber has not yet waited for are folded into one.
///
/// This is a same-instance latency optimization. Cross-instance subscribers
/// fall back to periodic store polling.
#[derive(Clone)]
pub struct TaskEventBroker {
    channels: Arc<Mutex<HashMap<String, Arc<Channel>>>>,
}

#[derive(Default)]
struct Channel {
    changed: Event,
    version: AtomicU64,
    removed: AtomicBool,
}

/// One subscriber's view of a task's wake-up signals.
pub struct TaskEvents {
    channel: Arc<Channel>,
    seen: u64,
}

impl TaskEvents {
    /// Waits for a notification sent since this subscriber subscribed or
    /// last returned from here, and returns at once if one already was.
    /// Returns `false` once the task's channel has been removed and every
    /// notification before that has been taken.
    pub async fn changed(&mut self) -> bool {
        loop {
            // Listen before looking, so that nothing sent in between is lost.
            let listener = self.channel.changed.listen();
            let version = self.channel.version.load(Ordering::SeqCst);
            if version != self.seen {
                self.seen = version;
                return true;
            }
            if self.channel.removed.load(Ordering::SeqCst) {
                return false;
            }
            listener.await;
        }
    }
}

impl TaskEventBroker {
    /// Creates a broker with no subscribers.
    pub fn new() -> Self {
        Self {
            channels: Arc::default(),
        }
    }

    fn channels(&self) -> MutexGuard<'_, HashMap<String, Arc<Channel>>> {
        self.channels.lock().expect("TaskEventBroker Mutex poisoned")
    }

    /// Subscribe to wake-up notifications for a task.
    pub fn subscribe(&self, task_id: &str) -> TaskEvents {
        let channel = Arc::clone(self.channels().entry(task_id.to_string()).or_default());
        let seen = channel.version.load(Ordering::SeqCst);
        TaskEvents { channel, seen }
    }

    /// Notify subscribers that new event data is available in the store for this task.
    /// Fire-and-forget — no error if there are no subscribers.
    pub fn notify(&self, task_id: &str) {
        let channel = self.channels().get(task_id).cloned();
        if let Some(channel) = channel {
            channel.version.fetch_add(1, Ordering::SeqCst);
            channel.changed.notify(usize::MAX);
        }
    }

    /// Remove a task's channel (cleanup after terminal state).
    pub fn remove(&self, task_id: &str) {
        let channel = self.channels().remove(task_id);
        if let Some(channel) = channel {
            channel.removed.store(true, Ordering::SeqCst);
            channel.changed.notify(usize::MAX);
        }
    }

    /// Check if a task has an active channel.
    pub fn has_channel(&self, task_id: &str) -> bool {
        self.channels().contains_key(task_id)
    }
}

impl Default for TaskEventBroker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================
    // Broker tests — wake-up signal semantics
    // =========================================================

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn subscriber_receives_notification() {
        let broker = TaskEventBroker::new();
        let mut rx = broker.subscribe("task-1");

        broker.notify("task-1");

        assert!(rx.changed().await, "a notification wakes the subscriber");
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn notifications_sent_before_the_wait_wake_it_once() {
        let broker = TaskEventBroker::new();
        let mut rx = broker.subscribe("task-2");

        broker.notify("task-2");
        broker.notify("task-2");

        assert!(rx.changed().await);
        assert!(futures::poll!(std::pin::pin!(rx.changed())).is_pending());
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn removing_the_channel_delivers_what_was_sent_then_ends() {
        let broker = TaskEventBroker::new();
        let mut rx = broker.subscribe("task-2b");

        broker.notify("task-2b");
        broker.remove("task-2b");

        assert!(rx.changed().await);
        assert!(!rx.changed().await);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn multiple_subscribers_all_notified() {
        let broker = TaskEventBroker::new();
        let mut rx1 = broker.subscribe("task-3");
        let mut rx2 = broker.subscribe("task-3");

        broker.notify("task-3");

        assert!(rx1.changed().await, "Subscriber 1 should be notified");
        assert!(rx2.changed().await, "Subscriber 2 should be notified");
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn notify_without_subscribers_does_not_error() {
        let broker = TaskEventBroker::new();
        // Should not panic or error
        broker.notify("task-4");
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn remove_cleans_up_channel() {
        let broker = TaskEventBroker::new();
        let _rx = broker.subscribe("task-5");
        assert!(broker.has_channel("task-5"));

        broker.remove("task-5");
        assert!(!broker.has_channel("task-5"));
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn cross_task_isolation() {
        let broker = TaskEventBroker::new();
        let mut rx_a = broker.subscribe("task-a");
        let mut rx_b = broker.subscribe("task-b");

        // Notify only task-a
        broker.notify("task-a");

        assert!(
            rx_a.changed().await,
            "task-a subscriber should be notified"
        );

        // task-b should have nothing — use try_recv to avoid blocking
        // (broadcast recv would block, so we check via a timeout)
        let result = tokio::time::timeout(std::time::Duration::from_millis(50), rx_b.changed()).await;
        assert!(result.is_err(), "task-b should NOT be notified");
    }

    // =========================================================
    // StreamEvent serialization tests (event type, not broker)
    // =========================================================

    #[test]
    fn stream_event_serialization_matches_proto() {
        let event = StreamEvent::StatusUpdate {
            status_update: StatusUpdatePayload {
                task_id: "t-1".to_string(),
                context_id: "c-1".to_string(),
                status: serde_json::json!({"state": "TASK_STATE_WORKING"}),
            },
        };
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("statusUpdate").is_some());
        assert_eq!(json["statusUpdate"]["taskId"], "t-1");
        assert_eq!(json["statusUpdate"]["contextId"], "c-1");

        let event = StreamEvent::ArtifactUpdate {
            artifact_update: ArtifactUpdatePayload {
                task_id: "t-2".to_string(),
                context_id: "c-2".to_string(),
                artifact: serde_json::json!({"artifactId": "a-1"}),
                append: true,
                last_chunk: true,
            },
        };
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("artifactUpdate").is_some());
        assert_eq!(json["artifactUpdate"]["append"], true);
        assert_eq!(json["artifactUpdate"]["lastChunk"], true);
    }

    #[test]
    fn is_terminal_detects_terminal_states() {
        for state in [
            "TASK_STATE_COMPLETED",
            "TASK_STATE_FAILED",
            "TASK_STATE_CANCELED",
            "TASK_STATE_REJECTED",
        ] {
            let event = StreamEvent::StatusUpdate {
                status_update: StatusUpdatePayload {
                    task_id: "t".into(),
                    context_id: "c".into(),
                    status: serde_json::json!({"state": state}),
                },
            };
            assert!(event.is_terminal(), "{state} should be terminal");
        }
    }

    #[test]
    fn is_terminal_rejects_non_terminal_states() {
        for state in [
            "TASK_STATE_SUBMITTED",
            "TASK_STATE_WORKING",
            "TASK_STATE_INPUT_REQUIRED",
        ] {
            let event = StreamEvent::StatusUpdate {
                status_update: StatusUpdatePayload {
                    task_id: "t".into(),
                    context_id: "c".into(),
                    status: serde_json::json!({"state": state}),
                },
            };
            assert!(!event.is_terminal(), "{state} should NOT be terminal");
        }
    }

    #[test]
    fn artifact_update_is_never_terminal() {
        let event = StreamEvent::ArtifactUpdate {
            artifact_update: ArtifactUpdatePayload {
                task_id: "t".into(),
                context_id: "c".into(),
                artifact: serde_json::json!({}),
                append: false,
                last_chunk: true,
            },
        };
        assert!(!event.is_terminal());
    }
}
