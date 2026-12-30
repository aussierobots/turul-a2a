//! In-memory storage backend, the default for tests and single-process servers.

use std::collections::{BTreeMap, VecDeque};
use std::hash::Hash;
use std::ops::Bound;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use indexmap::IndexMap;
use tokio::sync::RwLock;
use turul_a2a_types::{Artifact, Message, Task, TaskStatus};

use super::atomic::A2aAtomicStore;
use super::error::A2aStorageError;
use super::event_store::A2aEventStore;
use super::filter::{PushConfigListPage, TaskFilter, TaskListPage};
use super::retention::RetentionConfig;
use super::traits::{A2aPushNotificationStorage, A2aTaskStorage};
use crate::push::{
    A2aPushDeliveryStore, AbandonedReason, ClaimStatus, DeliveryClaim, DeliveryErrorClass,
    DeliveryOutcome, FailedDelivery, GaveUpReason,
};
use crate::streaming::StreamEvent;

/// Stored task with tenant/owner metadata not present in the proto Task.
#[derive(Debug, Clone)]
struct StoredTask {
    tenant: String,
    owner: String,
    task: Task,
    /// Last write of any kind; the age basis for TTL cleanup. ListTasks
    /// orders by the task's status timestamp instead.
    updated_at: String,
    /// cancel-requested marker. Storage-internal; never on wire.
    cancel_requested: bool,
    /// Executor-lease expiry, epoch microseconds. Storage-internal;
    /// written only by `supervisor_renew_executor_leases`, never on wire.
    lease_expires_at: Option<i64>,
    /// Causal floor: monotonic per-task event sequence
    /// maintained UNCONDITIONALLY on every atomic commit (regardless
    /// of `push_dispatch_enabled`). `create_config` reads this value
    /// to stamp the config's `registered_after_event_sequence`; the
    /// eligibility filter uses strict `<` against this floor so a
    /// config recorded at or after a terminal event is excluded from
    /// that event's fan-out. Zero until the first event commits.
    latest_event_sequence: u64,
}

/// Current UTC timestamp as ISO 8601 string.
fn now_iso() -> String {
    // Use a monotonic-friendly format: YYYY-MM-DDTHH:MM:SS.fffZ
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    // Simple formatting without chrono dependency
    format!("{secs:010}.{millis:03}")
}

/// Parse the integer-seconds prefix of a [`now_iso`] timestamp back
/// into seconds since the Unix epoch. Returns `None` for strings not
/// produced by `now_iso`. Used by age-based cleanup to compare a
/// task's last-update time against the configured TTL window.
fn epoch_secs(ts: &str) -> Option<u64> {
    ts.split('.').next()?.parse::<u64>().ok()
}

type TaskKey = (String, String); // (tenant, task_id)
type PushConfigKey = (String, String, String); // (tenant, task_id, config_id)
type EventKey = (String, String); // (tenant, task_id)
type PushDeliveryKey = (String, String, u64, String); // (tenant, task_id, event_sequence, config_id)

/// A single push-delivery claim row. Stored values are
/// exactly those required to satisfy the trait contract — no
/// credentials, no request bodies, no response bodies.
#[derive(Debug, Clone)]
struct StoredDeliveryClaim {
    claimant: String,
    /// Owner recorded on the first claim so the reclaim sweeper can
    /// call owner-scoped `get_task`. Not changed on re-claim.
    owner: String,
    generation: u64,
    claimed_at: std::time::SystemTime,
    expires_at: std::time::SystemTime,
    delivery_attempt_count: u32,
    status: ClaimStatus,
    first_attempted_at: Option<std::time::SystemTime>,
    last_attempted_at: Option<std::time::SystemTime>,
    last_http_status: Option<u16>,
    last_error_class: Option<DeliveryErrorClass>,
    gave_up_at: Option<std::time::SystemTime>,
    #[allow(dead_code)]
    gave_up_reason: Option<GaveUpReason>,
    #[allow(dead_code)]
    abandoned_reason: Option<AbandonedReason>,
}

impl StoredDeliveryClaim {
    fn as_claim(&self) -> DeliveryClaim {
        DeliveryClaim {
            claimant: self.claimant.clone(),
            owner: self.owner.clone(),
            generation: self.generation,
            claimed_at: self.claimed_at,
            delivery_attempt_count: self.delivery_attempt_count,
            status: self.status,
        }
    }
}

/// `(tenant, task_id, event_sequence)` lookup key for the
/// in-memory pending-dispatch map. Matches the tuple
/// `A2aPushDeliveryStore::record_pending_dispatch` writes.
type PendingDispatchKey = (String, String, u64);

/// In-memory event-log shape: per `EventKey`, the history of
/// `(event_sequence, event, appended_at)` tuples the atomic store
/// appended. `appended_at` is the age basis for TTL-driven cleanup. It is
/// read from a monotonic clock while the events lock is held, so a log is
/// ordered by age and the expired entries are always at its front. It is
/// storage-internal and stripped before events are returned over the trait
/// surface.
type EventLog = VecDeque<(u64, StreamEvent, Instant)>;

/// The most rows a cleanup handles in one hold of a write lock. A request
/// takes these locks many times, and each time can wait behind a hold, so
/// the holds are kept far shorter than the delete batches of a database.
const MAX_ROWS_PER_HOLD: usize = 16;

/// What a sweep did with one map entry.
struct Swept {
    /// Rows deleted, or one for an entry that was only examined.
    work: usize,
    deleted: u64,
    remove_entry: bool,
    /// The batch ran out with more to delete in this entry.
    unfinished: bool,
}

impl Swept {
    fn row(expired: bool) -> Self {
        Self {
            work: 1,
            deleted: u64::from(expired),
            remove_entry: expired,
            unfinished: false,
        }
    }
}

/// Visits the entries of `map` and returns the rows deleted. The write lock
/// is released, and other tasks are let run, after each `batch` of work;
/// `visit` is given what remains of the batch. The sweep resumes at the
/// position where it stopped and ends where the map ended when it began. An
/// entry that a concurrent removal moves behind that position waits for the
/// next sweep.
async fn sweep<K: Hash + Eq, V>(
    map: &RwLock<IndexMap<K, V>>,
    batch: usize,
    mut visit: impl FnMut(&mut V, usize) -> Swept,
) -> u64 {
    let mut at = 0;
    let mut end = None;
    let mut deleted = 0;
    loop {
        let mut guard = map.write().await;
        let end = end.get_or_insert(guard.len());
        let mut budget = batch;
        let mut removed = Vec::new();
        let mut done = false;
        while budget > 0 {
            let next = guard.get_index_mut(at).filter(|_| at < *end);
            let Some((_, value)) = next else {
                done = true;
                break;
            };
            let swept = visit(value, budget);
            deleted += swept.deleted;
            budget = budget.saturating_sub(swept.work.max(1));
            if swept.remove_entry {
                // The last entry takes this position and is visited next.
                removed.extend(guard.swap_remove_index(at));
                *end = (*end).min(guard.len());
            } else if !swept.unfinished {
                at += 1;
            }
        }
        drop(guard);
        // Freed outside the lock: an expired task takes far longer to free
        // than to remove, and every request wants the lock several times.
        drop(removed);
        if done {
            return deleted;
        }
        yield_now().await;
    }
}

/// [`sweep`] for an ordered map, resuming after the last key it visited.
async fn sweep_ordered<K: Ord + Clone, V>(
    map: &RwLock<BTreeMap<K, V>>,
    batch: usize,
    expired: impl Fn(&V) -> bool,
) -> u64 {
    let mut from: Bound<K> = Bound::Unbounded;
    let mut deleted = 0;
    loop {
        let mut guard = map.write().await;
        let mut examined = 0;
        let mut last = None;
        let mut remove = Vec::new();
        for (key, value) in guard.range((from, Bound::Unbounded)).take(batch) {
            examined += 1;
            last = Some(key);
            if expired(value) {
                remove.push(key.clone());
            }
        }
        let next = last.filter(|_| examined == batch).cloned();
        deleted += remove.len() as u64;
        for key in remove {
            guard.remove(&key);
        }
        drop(guard);
        match next {
            Some(key) => from = Bound::Excluded(key),
            None => return deleted,
        }
        yield_now().await;
    }
}

impl InMemoryA2aStorage {
    /// Drops the entries of `map` whose task nothing can refer to any more:
    /// the task is deleted and no push delivery of it is pending or in
    /// progress. With `events_keep`, an entry also stays while the task has
    /// events. Holds the locks for `batch` entries at a time.
    async fn forget_orphans<K: Hash + Eq, V>(
        &self,
        map: &RwLock<IndexMap<K, V>>,
        batch: usize,
        task_of: impl Fn(&K) -> TaskKey,
        events_keep: bool,
    ) {
        let mut at = 0;
        let mut end = None;
        loop {
            // In the order the atomic commits take them.
            let tasks = self.tasks.read().await;
            let mut entries = map.write().await;
            let events = self.events.read().await;
            let pending = self.pending_dispatches.read().await;
            let claims = self.push_delivery_claims.read().await;

            let end = end.get_or_insert(entries.len());
            for _ in 0..batch {
                if at >= *end {
                    return;
                }
                let Some((key, _)) = entries.get_index(at) else {
                    return;
                };
                let task = task_of(key);
                let (tenant, task_id) = &task;
                let referenced = tasks.contains_key(&task)
                    || events_keep && events.contains_key(&task)
                    || pending
                        .range((tenant.clone(), task_id.clone(), 0)..)
                        .next()
                        .is_some_and(|((t, id, _), _)| t == tenant && id == task_id)
                    || claims
                        .range((tenant.clone(), task_id.clone(), 0, String::new())..)
                        .take_while(|((t, id, ..), _)| t == tenant && id == task_id)
                        .any(|(_, claim)| {
                            matches!(claim.status, ClaimStatus::Pending | ClaimStatus::Attempting)
                        });
                if referenced {
                    at += 1;
                } else {
                    entries.swap_remove_index(at);
                    *end = (*end).min(entries.len());
                }
            }
            drop((tasks, entries, events, pending, claims));
            yield_now().await;
        }
    }
}

/// Returns to the executor once, so a long sweep does not hold its thread.
async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// An in-memory A2A storage backend.
///
/// Implements A2aTaskStorage, A2aPushNotificationStorage, A2aEventStore,
/// and A2aPushDeliveryStore on the same struct — every storage trait
/// the server consumes is backed by one concrete instance.
#[derive(Clone)]
pub struct InMemoryA2aStorage {
    tasks: Arc<RwLock<IndexMap<TaskKey, StoredTask>>>,
    push_configs: Arc<RwLock<IndexMap<PushConfigKey, StoredPushConfig>>>,
    events: Arc<RwLock<IndexMap<EventKey, EventLog>>>,
    event_counters: Arc<RwLock<IndexMap<EventKey, u64>>>,
    push_delivery_claims: Arc<RwLock<BTreeMap<PushDeliveryKey, StoredDeliveryClaim>>>,
    pending_dispatches: Arc<RwLock<BTreeMap<PendingDispatchKey, StoredPendingDispatch>>>,
    /// opt-in: when true, `update_task_status_with_events`
    /// writes an `a2a_push_pending_dispatches` row atomically with the
    /// task/event commit for terminal `StreamEvent::StatusUpdate` events.
    /// When false (default), the atomic commit is task + events only —
    /// non-push deployments never touch the pending-dispatches map.
    push_dispatch_enabled: bool,
    /// Age-based retention window. Zero TTLs (the default) disable
    /// cleanup entirely; a non-zero TTL makes `cleanup_expired` reap
    /// events older than the window and terminal tasks older than the
    /// window.
    retention: RetentionConfig,
}

/// Backing row for a pending-dispatch marker. Mirrors the public
/// `PendingDispatch` shape plus the owner/tenant the reclaim
/// sweeper needs to call owner-scoped `get_task`.
#[derive(Debug, Clone)]
struct StoredPendingDispatch {
    owner: String,
    recorded_at: std::time::SystemTime,
}

/// Backing row for a push notification config plus the causal-floor
/// stamp written at CAS time. The proto shape is what
/// the wire format requires; `registered_after_event_sequence` is
/// storage-internal and used only by the eligibility filter.
#[derive(Debug, Clone)]
struct StoredPushConfig {
    config: turul_a2a_proto::TaskPushNotificationConfig,
    registered_after_event_sequence: u64,
}

impl InMemoryA2aStorage {
    /// Creates an empty store with retention and push-dispatch markers disabled.
    pub fn new() -> Self {
        Self {
            tasks: Arc::new(RwLock::new(IndexMap::new())),
            push_configs: Arc::new(RwLock::new(IndexMap::new())),
            events: Arc::new(RwLock::new(IndexMap::new())),
            event_counters: Arc::new(RwLock::new(IndexMap::new())),
            push_delivery_claims: Arc::new(RwLock::new(BTreeMap::new())),
            pending_dispatches: Arc::new(RwLock::new(BTreeMap::new())),
            push_dispatch_enabled: false,
            retention: RetentionConfig::DISABLED,
        }
    }

    /// Sets the age-based retention window consulted by
    /// `cleanup_expired`. Defaults to no expiry.
    pub fn with_retention(mut self, retention: RetentionConfig) -> Self {
        self.retention = retention;
        self
    }

    /// Opts in to atomic pending-dispatch marker writes.
    ///
    /// Set to `true` when the deployment wires `push_delivery_store`; the
    /// server builder rejects any configuration where the flag and the
    /// delivery store disagree, in either direction.
    pub fn with_push_dispatch_enabled(mut self, enabled: bool) -> Self {
        self.push_dispatch_enabled = enabled;
        self
    }
}

impl Default for InMemoryA2aStorage {
    fn default() -> Self {
        Self::new()
    }
}

/// Apply include_artifacts filtering.
fn strip_artifacts(task: &Task, include: bool) -> Task {
    if include {
        return task.clone();
    }
    let mut proto = task.as_proto().clone();
    proto.artifacts.clear();
    Task::try_from(proto).unwrap_or_else(|_| task.clone())
}

#[async_trait]
impl A2aTaskStorage for InMemoryA2aStorage {
    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    async fn create_task(
        &self,
        tenant: &str,
        owner: &str,
        mut task: Task,
    ) -> Result<Task, A2aStorageError> {
        super::status_time::stamp_status(&mut task, &mut []);
        let key = (tenant.to_string(), task.id().to_string());
        let stored = StoredTask {
            tenant: tenant.to_string(),
            owner: owner.to_string(),
            task: task.clone(),
            updated_at: now_iso(),
            cancel_requested: false,
            lease_expires_at: None,
            latest_event_sequence: 0,
        };
        let mut tasks = self.tasks.write().await;
        tasks.insert(key, stored);
        Ok(task)
    }

    async fn get_task(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        history_length: Option<i32>,
    ) -> Result<Option<Task>, A2aStorageError> {
        let tasks = self.tasks.read().await;
        let key = (tenant.to_string(), task_id.to_string());
        match tasks.get(&key) {
            Some(stored) if stored.owner == owner => Ok(Some(super::trim_history(
                stored.task.clone(),
                history_length,
            ))),
            _ => Ok(None), // Not found or wrong owner — same result per spec
        }
    }

    async fn update_task(
        &self,
        tenant: &str,
        owner: &str,
        mut task: Task,
    ) -> Result<(), A2aStorageError> {
        super::status_time::stamp_status(&mut task, &mut []);
        let key = (tenant.to_string(), task.id().to_string());
        let mut tasks = self.tasks.write().await;
        match tasks.get(&key) {
            Some(stored) if stored.owner == owner => {
                // Preserve cancel_requested marker (monotonic; never
                // cleared by a full-task replacement) and latest_event_sequence
                // (monotonic; maintained by atomic commits).
                let cancel_requested = stored.cancel_requested;
                let lease_expires_at = stored.lease_expires_at;
                let latest_event_sequence = stored.latest_event_sequence;
                tasks.insert(
                    key,
                    StoredTask {
                        tenant: tenant.to_string(),
                        owner: owner.to_string(),
                        task,
                        updated_at: now_iso(),
                        cancel_requested,
                        lease_expires_at,
                        latest_event_sequence,
                    },
                );
                Ok(())
            }
            Some(_) => Err(A2aStorageError::OwnerMismatch {
                task_id: task.id().to_string(),
            }),
            None => Err(A2aStorageError::TaskNotFound(task.id().to_string())),
        }
    }

    async fn delete_task(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
    ) -> Result<bool, A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let mut tasks = self.tasks.write().await;
        match tasks.get(&key) {
            Some(stored) if stored.owner == owner => {
                tasks.swap_remove(&key);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn list_tasks(&self, filter: TaskFilter) -> Result<TaskListPage, A2aStorageError> {
        let page_size = filter.resolved_page_size()?;
        let cursor = filter
            .page_token
            .as_deref()
            .map(super::status_time::decode_cursor)
            .transpose()?;
        let tasks = self.tasks.read().await;

        // Filter
        let mut filtered: Vec<(String, &StoredTask)> = tasks
            .values()
            .filter(|s| {
                if let Some(ref t) = filter.tenant
                    && s.tenant != *t
                {
                    return false;
                }
                if let Some(ref o) = filter.owner
                    && s.owner != *o
                {
                    return false;
                }
                if let Some(ref ctx) = filter.context_id
                    && s.task.context_id() != ctx.as_str()
                {
                    return false;
                }
                if let Some(ref status) = filter.status
                    && let Some(ts) = s.task.status()
                    && let Ok(state) = ts.state()
                    && state != *status
                {
                    return false;
                }
                filter.admits_status_time(&s.task)
            })
            .map(|s| (super::status_time::sort_key(&s.task), s))
            .collect();

        // Status timestamp descending, task_id descending as tiebreak.
        filtered.sort_by(|(a_key, a), (b_key, b)| {
            b_key.cmp(a_key).then_with(|| b.task.id().cmp(a.task.id()))
        });

        let total_size = filtered.len() as i32;

        // The cursor is the (sort key, task_id) of the previous page's
        // last task; this page starts at the first task sorting after it.
        let start_idx = match cursor {
            Some(cursor) => filtered
                .iter()
                .position(|(key, s)| (key.as_str(), s.task.id()) < cursor)
                .unwrap_or(filtered.len()),
            None => 0,
        };

        let end_idx = (start_idx + page_size as usize).min(filtered.len());
        let page_tasks: Vec<Task> = filtered[start_idx..end_idx]
            .iter()
            .map(|(_, s)| {
                let t = super::trim_history(s.task.clone(), filter.history_length);
                strip_artifacts(&t, filter.include_artifacts.unwrap_or(false))
            })
            .collect();

        let next_page_token = if end_idx < filtered.len() {
            let (key, last) = &filtered[end_idx - 1];
            super::status_time::encode_cursor(key, last.task.id())
        } else {
            String::new()
        };

        Ok(TaskListPage {
            tasks: page_tasks,
            next_page_token,
            page_size,
            total_size,
        })
    }

    async fn update_task_status(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        new_status: TaskStatus,
    ) -> Result<Task, A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let mut tasks = self.tasks.write().await;
        let stored = tasks
            .get(&key)
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;

        if stored.owner != owner {
            return Err(A2aStorageError::OwnerMismatch {
                task_id: task_id.to_string(),
            });
        }

        // Get current state
        let current_state = stored
            .task
            .status()
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?
            .state()
            .map_err(A2aStorageError::TypeError)?;

        let new_state = new_status.state().map_err(A2aStorageError::TypeError)?;

        // Validate state machine transition
        turul_a2a_types::state_machine::validate_transition(current_state, new_state).map_err(
            |e| match e {
                turul_a2a_types::A2aTypeError::InvalidTransition { current, requested } => {
                    A2aStorageError::InvalidTransition {
                        task_id: task_id.to_string(),
                        current,
                        requested,
                    }
                }
                turul_a2a_types::A2aTypeError::TerminalState(s) => A2aStorageError::TerminalState {
                    task_id: task_id.to_string(),
                    state: s,
                },
                other => A2aStorageError::TypeError(other),
            },
        )?;

        // Update status on proto
        let mut proto = stored.task.as_proto().clone();
        proto.status = Some(new_status.into_proto());
        let mut updated_task = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        super::status_time::stamp_status(&mut updated_task, &mut []);

        // Preserve cancel_requested (monotonic) and latest_event_sequence
        // (monotonic, maintained by atomic commits only).
        let cancel_requested = stored.cancel_requested;
        let lease_expires_at = stored.lease_expires_at;
        let latest_event_sequence = stored.latest_event_sequence;
        tasks.insert(
            key,
            StoredTask {
                tenant: tenant.to_string(),
                owner: owner.to_string(),
                task: updated_task.clone(),
                updated_at: now_iso(),
                cancel_requested,
                lease_expires_at,
                latest_event_sequence,
            },
        );

        Ok(updated_task)
    }

    async fn append_message(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        message: Message,
    ) -> Result<(), A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let mut tasks = self.tasks.write().await;
        let stored = tasks
            .get_mut(&key)
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;

        if stored.owner != owner {
            return Err(A2aStorageError::OwnerMismatch {
                task_id: task_id.to_string(),
            });
        }

        stored.task.append_message(message);
        Ok(())
    }

    async fn append_artifact(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        artifact: Artifact,
        append: bool,
        _last_chunk: bool,
    ) -> Result<(), A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let mut tasks = self.tasks.write().await;
        let stored = tasks
            .get_mut(&key)
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;

        if stored.owner != owner {
            return Err(A2aStorageError::OwnerMismatch {
                task_id: task_id.to_string(),
            });
        }

        if append {
            // Find existing artifact with same ID and append parts
            let proto_task = stored.task.as_proto_mut();
            if let Some(existing) = proto_task
                .artifacts
                .iter_mut()
                .find(|a| a.artifact_id == artifact.as_proto().artifact_id)
            {
                existing.parts.extend(artifact.into_proto().parts);
                // A write keeps the task alive for TTL cleanup; it does
                // not change the status, so the listing order holds.
                stored.updated_at = now_iso();
                return Ok(());
            }
        }

        // No existing or append=false: add/replace
        stored.task.append_artifact(artifact);
        stored.updated_at = now_iso();
        Ok(())
    }

    async fn task_count(&self) -> Result<usize, A2aStorageError> {
        Ok(self.tasks.read().await.len())
    }

    async fn maintenance(&self) -> Result<(), A2aStorageError> {
        Ok(())
    }

    async fn set_cancel_requested(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
    ) -> Result<(), A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let mut tasks = self.tasks.write().await;
        let stored = tasks
            .get_mut(&key)
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;
        // Owner mismatch → anti-enumeration: return TaskNotFound.
        if stored.owner != owner {
            return Err(A2aStorageError::TaskNotFound(task_id.to_string()));
        }
        // Terminal → reject contract. Uses TerminalState
        // (the state-machine-style signal); router maps it to TaskNotCancelable.
        let state = stored
            .task
            .status()
            .and_then(|s| s.state().ok())
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;
        if turul_a2a_types::state_machine::is_terminal(state) {
            return Err(A2aStorageError::TerminalState {
                task_id: task_id.to_string(),
                state,
            });
        }
        // Idempotent: already true → no-op success.
        stored.cancel_requested = true;
        Ok(())
    }
}

#[async_trait]
impl crate::storage::A2aCancellationSupervisor for InMemoryA2aStorage {
    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    async fn supervisor_get_cancel_requested(
        &self,
        tenant: &str,
        task_id: &str,
    ) -> Result<bool, A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let tasks = self.tasks.read().await;
        let Some(stored) = tasks.get(&key) else {
            return Ok(false);
        };
        // Ignore the marker if the task is already terminal — supervisor
        // treats "already terminal" and "no cancel needed" identically.
        let state = stored.task.status().and_then(|s| s.state().ok());
        let terminal = state
            .map(turul_a2a_types::state_machine::is_terminal)
            .unwrap_or(false);
        Ok(stored.cancel_requested && !terminal)
    }

    async fn supervisor_list_cancel_requested(
        &self,
        tenant: &str,
        task_ids: &[String],
    ) -> Result<Vec<String>, A2aStorageError> {
        let tasks = self.tasks.read().await;
        let mut out = Vec::new();
        for task_id in task_ids {
            let key = (tenant.to_string(), task_id.clone());
            if let Some(stored) = tasks.get(&key) {
                let state = stored.task.status().and_then(|s| s.state().ok());
                let terminal = state
                    .map(turul_a2a_types::state_machine::is_terminal)
                    .unwrap_or(false);
                if stored.cancel_requested && !terminal {
                    out.push(task_id.clone());
                }
            }
        }
        Ok(out)
    }

    async fn supervisor_renew_executor_leases(
        &self,
        tenant: &str,
        task_ids: &[String],
        expires_at_micros: Option<i64>,
    ) -> Result<(), A2aStorageError> {
        let mut tasks = self.tasks.write().await;
        for task_id in task_ids {
            if let Some(stored) = tasks.get_mut(&(tenant.to_string(), task_id.clone())) {
                stored.lease_expires_at = expires_at_micros;
            }
        }
        Ok(())
    }

    async fn supervisor_list_expired_executor_leases(
        &self,
        now_micros: i64,
    ) -> Result<Vec<super::traits::SupervisedTask>, A2aStorageError> {
        let tasks = self.tasks.read().await;
        Ok(tasks
            .values()
            .filter(|stored| {
                stored.lease_expires_at.is_some_and(|l| l < now_micros)
                    && stored
                        .task
                        .status()
                        .and_then(|s| s.state().ok())
                        .is_some_and(|s| {
                            turul_a2a_types::state_machine::EXECUTOR_HELD_STATES.contains(&s)
                        })
            })
            .map(|stored| {
                super::traits::SupervisedTask::new(
                    stored.tenant.clone(),
                    stored.task.id(),
                    stored.owner.clone(),
                    stored.task.context_id(),
                )
            })
            .collect())
    }

    async fn supervisor_list_idle_client_held_tasks(
        &self,
        status_before_micros: i64,
        limit: usize,
    ) -> Result<Vec<super::traits::SupervisedTask>, A2aStorageError> {
        let before = super::status_time::key_of_micros(status_before_micros);
        let tasks = self.tasks.read().await;
        Ok(tasks
            .values()
            .filter(|stored| {
                stored
                    .task
                    .status()
                    .and_then(|s| s.state().ok())
                    .is_some_and(|s| {
                        turul_a2a_types::state_machine::CLIENT_HELD_STATES.contains(&s)
                    })
                    && super::status_time::sort_key(&stored.task) < before
            })
            .take(limit)
            .map(|stored| {
                super::traits::SupervisedTask::new(
                    stored.tenant.clone(),
                    stored.task.id(),
                    stored.owner.clone(),
                    stored.task.context_id(),
                )
            })
            .collect())
    }
}

#[async_trait]
impl A2aPushNotificationStorage for InMemoryA2aStorage {
    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    async fn create_config(
        &self,
        tenant: &str,
        mut config: turul_a2a_proto::TaskPushNotificationConfig,
    ) -> Result<turul_a2a_proto::TaskPushNotificationConfig, A2aStorageError> {
        if config.id.is_empty() {
            config.id = uuid::Uuid::now_v7().to_string();
        }
        let task_key = (tenant.to_string(), config.task_id.clone());
        let push_key = (
            tenant.to_string(),
            config.task_id.clone(),
            config.id.clone(),
        );

        // The config is stamped with the task's latest event sequence, its causal floor.
        // Commits need `tasks` for writing, so none lands between the read and the insert.
        let tasks = self.tasks.read().await;
        let floor = tasks.get(&task_key).map_or(0, |t| t.latest_event_sequence);
        self.push_configs.write().await.insert(
            push_key,
            StoredPushConfig {
                config: config.clone(),
                registered_after_event_sequence: floor,
            },
        );
        drop(tasks);
        Ok(config)
    }

    async fn get_config(
        &self,
        tenant: &str,
        task_id: &str,
        config_id: &str,
    ) -> Result<Option<turul_a2a_proto::TaskPushNotificationConfig>, A2aStorageError> {
        let key = (
            tenant.to_string(),
            task_id.to_string(),
            config_id.to_string(),
        );
        Ok(self
            .push_configs
            .read()
            .await
            .get(&key)
            .map(|s| s.config.clone()))
    }

    async fn list_configs(
        &self,
        tenant: &str,
        task_id: &str,
        page_token: Option<&str>,
        page_size: Option<i32>,
    ) -> Result<PushConfigListPage, A2aStorageError> {
        let configs = self.push_configs.read().await;
        let mut matching: Vec<_> = configs
            .iter()
            .filter(|((t, tid, _), _)| t == tenant && tid == task_id)
            .map(|(_, v)| v.config.clone())
            .collect();

        // Deterministic order by config id
        matching.sort_by(|a, b| a.id.cmp(&b.id));

        let page_size = super::filter::push_config_page_size(page_size) as usize;

        let start_idx = if let Some(token) = page_token {
            matching
                .iter()
                .position(|c| c.id.as_str() > token)
                .unwrap_or(matching.len())
        } else {
            0
        };

        let end_idx = (start_idx + page_size).min(matching.len());
        let page_configs = matching[start_idx..end_idx].to_vec();

        let next_page_token = if end_idx < matching.len() {
            page_configs
                .last()
                .map(|c| c.id.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };

        Ok(PushConfigListPage {
            configs: page_configs,
            next_page_token,
        })
    }

    async fn delete_config(
        &self,
        tenant: &str,
        task_id: &str,
        config_id: &str,
    ) -> Result<(), A2aStorageError> {
        let key = (
            tenant.to_string(),
            task_id.to_string(),
            config_id.to_string(),
        );
        self.push_configs.write().await.swap_remove(&key);
        Ok(()) // Idempotent
    }

    async fn list_configs_eligible_at_event(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
        page_token: Option<&str>,
        page_size: Option<i32>,
    ) -> Result<PushConfigListPage, A2aStorageError> {
        let configs = self.push_configs.read().await;
        let mut matching: Vec<_> = configs
            .iter()
            .filter(|((t, tid, _), stored)| {
                t == tenant
                    && tid == task_id
                    && stored.registered_after_event_sequence < event_sequence
            })
            .map(|(_, v)| v.config.clone())
            .collect();

        matching.sort_by(|a, b| a.id.cmp(&b.id));

        let page_size = super::filter::push_config_page_size(page_size) as usize;
        let start_idx = if let Some(token) = page_token {
            matching
                .iter()
                .position(|c| c.id.as_str() > token)
                .unwrap_or(matching.len())
        } else {
            0
        };
        let end_idx = (start_idx + page_size).min(matching.len());
        let page_configs = matching[start_idx..end_idx].to_vec();
        let next_page_token = if end_idx < matching.len() {
            page_configs
                .last()
                .map(|c| c.id.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        Ok(PushConfigListPage {
            configs: page_configs,
            next_page_token,
        })
    }
}

#[async_trait]
impl A2aEventStore for InMemoryA2aStorage {
    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    async fn append_event(
        &self,
        tenant: &str,
        task_id: &str,
        event: StreamEvent,
    ) -> Result<u64, A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());

        // Hold both locks for the entire operation to prevent interleaving
        // with atomic methods. Lock order: event_counters → events
        // (consistent with atomic methods which acquire tasks first, then these).
        let mut counters = self.event_counters.write().await;
        let mut events = self.events.write().await;

        let counter = counters.entry(key.clone()).or_insert(0);
        *counter += 1;
        let seq = *counter;

        events
            .entry(key)
            .or_default()
            .push_back((seq, event, Instant::now()));

        Ok(seq)
    }

    async fn get_events_after(
        &self,
        tenant: &str,
        task_id: &str,
        after_sequence: u64,
    ) -> Result<Vec<(u64, StreamEvent)>, A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let events = self.events.read().await;
        let task_events = events.get(&key);

        match task_events {
            Some(evts) => Ok(evts
                .iter()
                .filter(|(seq, _, _)| *seq > after_sequence)
                .map(|(seq, event, _)| (*seq, event.clone()))
                .collect()),
            None => Ok(vec![]),
        }
    }

    async fn latest_sequence(&self, tenant: &str, task_id: &str) -> Result<u64, A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string());
        let counters = self.event_counters.read().await;
        Ok(*counters.get(&key).unwrap_or(&0))
    }

    async fn cleanup_expired(&self) -> Result<u64, A2aStorageError> {
        let task_ttl_seconds = self.retention.task_ttl_seconds;
        let event_ttl_seconds = self.retention.event_ttl_seconds;
        let batch = self.retention.batch().min(MAX_ROWS_PER_HOLD);
        let now = std::time::SystemTime::now();

        // Failed push deliveries past their retention, independent of
        // the task and event TTLs.
        let mut removed = sweep_ordered(&self.push_delivery_claims, batch, |row| {
            row.status == ClaimStatus::GaveUp && row.expires_at < now
        })
        .await;

        // Tasks: age-based on `updated_at`, terminal tasks only. A live
        // task is never reaped however old.
        if task_ttl_seconds > 0 {
            let now_secs = now
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            removed += sweep(&self.tasks, batch, |stored, _| {
                Swept::row(
                    stored
                        .task
                        .status()
                        .and_then(|s| s.state().ok())
                        .is_some_and(turul_a2a_types::state_machine::is_terminal)
                        && epoch_secs(&stored.updated_at)
                            .is_some_and(|t| now_secs.saturating_sub(t) >= task_ttl_seconds),
                )
            })
            .await;
        }

        // Events: age-based on each entry's append time, taken from the
        // front of each log; an emptied log is removed.
        if event_ttl_seconds > 0 {
            let ttl = Duration::from_secs(event_ttl_seconds);
            let expired = |entry: &(u64, StreamEvent, Instant)| entry.2.elapsed() >= ttl;
            removed += sweep(&self.events, batch, |log, budget| {
                let n = log.iter().take(budget).take_while(|e| expired(e)).count();
                log.drain(..n);
                Swept {
                    work: n,
                    deleted: n as u64,
                    remove_entry: log.is_empty(),
                    unfinished: n == budget && log.front().is_some_and(expired),
                }
            })
            .await;
        }

        // Neither is counted: they are bookkeeping and sub-records of tasks.
        self.forget_orphans(&self.event_counters, batch, TaskKey::clone, true)
            .await;
        if task_ttl_seconds > 0 {
            let task_of = |(tenant, task_id, _): &PushConfigKey| (tenant.clone(), task_id.clone());
            self.forget_orphans(&self.push_configs, batch, task_of, false)
                .await;
        }

        Ok(removed)
    }
}

#[async_trait]
impl A2aAtomicStore for InMemoryA2aStorage {
    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    fn push_dispatch_enabled(&self) -> bool {
        self.push_dispatch_enabled
    }

    async fn create_task_with_events(
        &self,
        tenant: &str,
        owner: &str,
        mut task: Task,
        mut events: Vec<StreamEvent>,
    ) -> Result<(Task, Vec<u64>), A2aStorageError> {
        super::status_time::stamp_status(&mut task, &mut events);
        // Acquire all locks in consistent order: tasks → event_counters → events
        let mut tasks = self.tasks.write().await;
        let mut counters = self.event_counters.write().await;
        let mut event_map = self.events.write().await;

        let task_key = (tenant.to_string(), task.id().to_string());
        let event_key = (tenant.to_string(), task.id().to_string());

        // Append events with atomic sequence assignment first so we
        // know the max sequence to stamp on the task row.
        let mut sequences = Vec::with_capacity(events.len());
        let task_events = event_map.entry(event_key.clone()).or_default();
        let counter = counters.entry(event_key).or_insert(0);

        for event in events {
            *counter += 1;
            let seq = *counter;
            sequences.push(seq);
            task_events.push_back((seq, event, Instant::now()));
        }

        // latest_event_sequence = max(0, new_seqs). Maintained
        // UNCONDITIONALLY so the causal floor stays
        // valid if push is enabled later.
        let latest_event_sequence = sequences.iter().copied().max().unwrap_or(0);

        tasks.insert(
            task_key,
            StoredTask {
                tenant: tenant.to_string(),
                owner: owner.to_string(),
                task: task.clone(),
                updated_at: now_iso(),
                cancel_requested: false,
                lease_expires_at: None,
                latest_event_sequence,
            },
        );

        Ok((task, sequences))
    }

    async fn update_task_status_with_events(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        new_status: TaskStatus,
        mut events: Vec<StreamEvent>,
    ) -> Result<(Task, Vec<u64>), A2aStorageError> {
        // Acquire all locks in consistent order:
        // tasks → event_counters → events → pending_dispatches.
        // The last guard is held only when the push_dispatch opt-in is on
        // so the non-push path never contends on it.
        // A READ guard on push_configs lets the marker-write loop below
        // skip the marker when no config exists for the task. A config
        // registered after a terminal event is not eligible for it anyway
        // (the `registered_after_event_sequence` filter excludes it), so
        // this needs no read-modify-write atomicity against registration.
        // Taken after `tasks`, the order `create_config` takes the two.
        let mut tasks = self.tasks.write().await;
        let push_configs_snapshot = if self.push_dispatch_enabled {
            Some(self.push_configs.read().await)
        } else {
            None
        };
        let mut counters = self.event_counters.write().await;
        let mut event_map = self.events.write().await;
        let mut pending_dispatches = if self.push_dispatch_enabled {
            Some(self.pending_dispatches.write().await)
        } else {
            None
        };

        let task_key = (tenant.to_string(), task_id.to_string());
        let event_key = (tenant.to_string(), task_id.to_string());

        // Validate task exists and owner matches
        let stored = tasks
            .get(&task_key)
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;

        if stored.owner != owner {
            return Err(A2aStorageError::OwnerMismatch {
                task_id: task_id.to_string(),
            });
        }

        // Validate state machine transition
        let current_state = stored
            .task
            .status()
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?
            .state()
            .map_err(A2aStorageError::TypeError)?;

        let new_state = new_status.state().map_err(A2aStorageError::TypeError)?;

        // Terminal-write CAS contract: the state machine
        // emits `TerminalState` when `current_state` is terminal, which we
        // translate to `TerminalStateAlreadySet` — the CAS "you lost the
        // race" signal. Non-terminal illegal transitions remain
        // `InvalidTransition`. Because this whole method holds the tasks
        // write lock for the entire read-check-write, the CAS is
        // guaranteed atomic in-process.
        turul_a2a_types::state_machine::validate_transition(current_state, new_state).map_err(
            |e| match e {
                turul_a2a_types::A2aTypeError::InvalidTransition { current, requested } => {
                    A2aStorageError::InvalidTransition {
                        task_id: task_id.to_string(),
                        current,
                        requested,
                    }
                }
                turul_a2a_types::A2aTypeError::TerminalState(s) => {
                    A2aStorageError::TerminalStateAlreadySet {
                        task_id: task_id.to_string(),
                        current_state: s.wire_name().to_string(),
                    }
                }
                other => A2aStorageError::TypeError(other),
            },
        )?;

        // Update task status
        let mut proto = stored.task.as_proto().clone();
        proto.status = Some(new_status.into_proto());
        let mut updated_task = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        super::status_time::stamp_status(&mut updated_task, &mut events);

        // Preserve cancel_requested (monotonic) and snapshot previous
        // latest_event_sequence; the final value is max(prev, new_seqs).
        let cancel_requested = stored.cancel_requested;
        let lease_expires_at = stored.lease_expires_at;
        let prev_latest = stored.latest_event_sequence;

        // Append events with atomic sequence assignment. When the
        // push_dispatch opt-in is on, also write a pending-dispatch
        // marker for each terminal StatusUpdate in the same atomic
        // boundary.
        let mut sequences = Vec::with_capacity(events.len());
        let task_events = event_map.entry(event_key.clone()).or_default();
        let counter = counters.entry(event_key).or_insert(0);

        for event in events {
            *counter += 1;
            let seq = *counter;
            sequences.push(seq);

            if let Some(guard) = pending_dispatches.as_mut()
                && event.is_terminal()
                && matches!(event, StreamEvent::StatusUpdate { .. })
            {
                // Skip the marker write if no push configs exist for
                // the task. Configs registered after terminal are not
                // eligible for that terminal event anyway, so skipping
                // costs zero correctness
                // and avoids steady-state row accumulation for
                // deployments that terminate tasks without ever
                // registering a webhook.
                let has_configs = push_configs_snapshot.as_ref().is_some_and(|cfgs| {
                    cfgs.keys()
                        .any(|(t, tid, _)| t.as_str() == tenant && tid.as_str() == task_id)
                });
                if has_configs {
                    guard.insert(
                        (tenant.to_string(), task_id.to_string(), seq),
                        StoredPendingDispatch {
                            owner: owner.to_string(),
                            recorded_at: std::time::SystemTime::now(),
                        },
                    );
                }
            }

            task_events.push_back((seq, event, Instant::now()));
        }

        // Maintain latest_event_sequence UNCONDITIONALLY: monotonic
        // and maintained by atomic commits only.
        let new_latest = sequences
            .iter()
            .copied()
            .max()
            .map(|m| m.max(prev_latest))
            .unwrap_or(prev_latest);

        tasks.insert(
            task_key,
            StoredTask {
                tenant: tenant.to_string(),
                owner: owner.to_string(),
                task: updated_task.clone(),
                updated_at: now_iso(),
                cancel_requested,
                lease_expires_at,
                latest_event_sequence: new_latest,
            },
        );

        Ok((updated_task, sequences))
    }

    async fn update_task_with_events(
        &self,
        tenant: &str,
        owner: &str,
        mut task: Task,
        mut events: Vec<StreamEvent>,
    ) -> Result<Vec<u64>, A2aStorageError> {
        super::status_time::stamp_status(&mut task, &mut events);
        // Acquire all locks in consistent order: tasks → event_counters → events
        let mut tasks = self.tasks.write().await;
        let mut counters = self.event_counters.write().await;
        let mut event_map = self.events.write().await;

        let task_key = (tenant.to_string(), task.id().to_string());
        let event_key = (tenant.to_string(), task.id().to_string());

        // Validate task exists and owner matches
        match tasks.get(&task_key) {
            Some(stored) if stored.owner == owner => {}
            Some(_) => {
                return Err(A2aStorageError::OwnerMismatch {
                    task_id: task.id().to_string(),
                });
            }
            None => {
                return Err(A2aStorageError::TaskNotFound(task.id().to_string()));
            }
        }

        // Terminal-preservation CAS: if the
        // persisted task is already terminal, refuse the write and
        // commit nothing — a full-task replacement must not silently
        // overwrite a terminal committed by a concurrent writer.
        if let Some(stored) = tasks.get(&task_key)
            && let Some(status) = stored.task.status()
            && let Ok(state) = status.state()
            && turul_a2a_types::state_machine::is_terminal(state)
        {
            return Err(A2aStorageError::TerminalStateAlreadySet {
                task_id: task.id().to_string(),
                current_state: state.wire_name().to_string(),
            });
        }

        // Preserve cancel_requested (monotonic) and snapshot
        // latest_event_sequence so it can extend (never shrink) even
        // when the full-task replacement rewrites task JSON.
        let (cancel_requested, lease_expires_at, prev_latest) = tasks
            .get(&task_key)
            .map(|s| {
                (
                    s.cancel_requested,
                    s.lease_expires_at,
                    s.latest_event_sequence,
                )
            })
            .unwrap_or((false, None, 0));

        // Append events with atomic sequence assignment.
        let mut sequences = Vec::with_capacity(events.len());
        let task_events = event_map.entry(event_key.clone()).or_default();
        let counter = counters.entry(event_key).or_insert(0);

        for event in events {
            *counter += 1;
            let seq = *counter;
            sequences.push(seq);
            task_events.push_back((seq, event, Instant::now()));
        }

        // Maintain latest_event_sequence UNCONDITIONALLY: monotonic
        // and maintained by atomic commits only.
        let new_latest = sequences
            .iter()
            .copied()
            .max()
            .map(|m| m.max(prev_latest))
            .unwrap_or(prev_latest);

        tasks.insert(
            task_key,
            StoredTask {
                tenant: tenant.to_string(),
                owner: owner.to_string(),
                task,
                updated_at: now_iso(),
                cancel_requested,
                lease_expires_at,
                latest_event_sequence: new_latest,
            },
        );

        Ok(sequences)
    }
}

#[async_trait]
impl A2aPushDeliveryStore for InMemoryA2aStorage {
    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    async fn claim_delivery(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
        config_id: &str,
        claimant: &str,
        owner: &str,
        claim_expiry: std::time::Duration,
    ) -> Result<DeliveryClaim, A2aStorageError> {
        let key: PushDeliveryKey = (
            tenant.to_string(),
            task_id.to_string(),
            event_sequence,
            config_id.to_string(),
        );
        let now = std::time::SystemTime::now();
        let expires_at = now + claim_expiry;
        let mut claims = self.push_delivery_claims.write().await;

        if let Some(existing) = claims.get(&key) {
            let is_terminal = matches!(
                existing.status,
                ClaimStatus::Succeeded | ClaimStatus::GaveUp | ClaimStatus::Abandoned
            );
            let still_live = existing.expires_at > now;
            if is_terminal || still_live {
                return Err(A2aStorageError::ClaimAlreadyHeld {
                    tenant: tenant.to_string(),
                    task_id: task_id.to_string(),
                    event_sequence,
                    config_id: config_id.to_string(),
                });
            }
            // Re-claim after expiry: advance generation; preserve
            // delivery_attempt_count AND owner (owner is a property of
            // the underlying push config, not the claimant); reset
            // status to Pending; refresh claimed_at and expires_at;
            // replace claimant.
            let new_claim = StoredDeliveryClaim {
                claimant: claimant.to_string(),
                owner: existing.owner.clone(),
                generation: existing.generation + 1,
                claimed_at: now,
                expires_at,
                delivery_attempt_count: existing.delivery_attempt_count,
                status: ClaimStatus::Pending,
                first_attempted_at: existing.first_attempted_at,
                last_attempted_at: existing.last_attempted_at,
                last_http_status: existing.last_http_status,
                last_error_class: existing.last_error_class,
                gave_up_at: None,
                gave_up_reason: None,
                abandoned_reason: None,
            };
            let out = new_claim.as_claim();
            claims.insert(key, new_claim);
            return Ok(out);
        }

        let fresh = StoredDeliveryClaim {
            claimant: claimant.to_string(),
            owner: owner.to_string(),
            generation: 1,
            claimed_at: now,
            expires_at,
            delivery_attempt_count: 0,
            status: ClaimStatus::Pending,
            first_attempted_at: None,
            last_attempted_at: None,
            last_http_status: None,
            last_error_class: None,
            gave_up_at: None,
            gave_up_reason: None,
            abandoned_reason: None,
        };
        let out = fresh.as_claim();
        claims.insert(key, fresh);
        Ok(out)
    }

    async fn record_attempt_started(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
        config_id: &str,
        claimant: &str,
        claim_generation: u64,
    ) -> Result<u32, A2aStorageError> {
        let key: PushDeliveryKey = (
            tenant.to_string(),
            task_id.to_string(),
            event_sequence,
            config_id.to_string(),
        );
        let now = std::time::SystemTime::now();
        let mut claims = self.push_delivery_claims.write().await;
        let row = claims
            .get_mut(&key)
            .ok_or_else(|| A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            })?;
        if row.claimant != claimant || row.generation != claim_generation {
            return Err(A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            });
        }
        // Terminal rows are frozen: a matching (claimant, generation)
        // that has already committed a terminal cannot restart an
        // attempt. Same signal as fencing — the retry loop must stop.
        if matches!(
            row.status,
            ClaimStatus::Succeeded | ClaimStatus::GaveUp | ClaimStatus::Abandoned
        ) {
            return Err(A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            });
        }
        row.delivery_attempt_count = row.delivery_attempt_count.saturating_add(1);
        if matches!(row.status, ClaimStatus::Pending) {
            row.status = ClaimStatus::Attempting;
        }
        if row.first_attempted_at.is_none() {
            row.first_attempted_at = Some(now);
        }
        row.last_attempted_at = Some(now);
        Ok(row.delivery_attempt_count)
    }

    async fn record_delivery_outcome(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
        config_id: &str,
        claimant: &str,
        claim_generation: u64,
        outcome: DeliveryOutcome,
    ) -> Result<(), A2aStorageError> {
        let key: PushDeliveryKey = (
            tenant.to_string(),
            task_id.to_string(),
            event_sequence,
            config_id.to_string(),
        );
        let now = std::time::SystemTime::now();
        let mut claims = self.push_delivery_claims.write().await;
        let row = claims
            .get_mut(&key)
            .ok_or_else(|| A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            })?;
        if row.claimant != claimant || row.generation != claim_generation {
            return Err(A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            });
        }

        // Terminal rows are frozen: once Succeeded/GaveUp/Abandoned
        // has been committed, any subsequent outcome — same terminal
        // (idempotent) or different (cross-over) — is a no-op. The
        // stored row is never mutated away from its terminal. This
        // protects against dispatcher double-dispatch AND against a
        // worker that confuses its own state.
        if matches!(
            row.status,
            ClaimStatus::Succeeded | ClaimStatus::GaveUp | ClaimStatus::Abandoned
        ) {
            return Ok(());
        }

        match outcome {
            DeliveryOutcome::Succeeded { http_status } => {
                row.status = ClaimStatus::Succeeded;
                row.last_http_status = Some(http_status);
                // Ensure first/last_attempted_at exist even if the
                // worker skipped record_attempt_started (e.g.,
                // immediate success paths in tests).
                if row.first_attempted_at.is_none() {
                    row.first_attempted_at = Some(now);
                }
                row.last_attempted_at = Some(now);
            }
            DeliveryOutcome::Retry {
                http_status,
                error_class,
                next_attempt_at: _,
            } => {
                // Retry never changes generation/claimant; keeps the
                // claim in Attempting and updates diagnostics. Does
                // NOT increment delivery_attempt_count.
                row.status = ClaimStatus::Attempting;
                row.last_http_status = http_status;
                row.last_error_class = Some(error_class);
                row.last_attempted_at = Some(now);
            }
            DeliveryOutcome::GaveUp {
                reason,
                last_error_class,
                last_http_status,
                retained_until,
            } => {
                row.status = ClaimStatus::GaveUp;
                // A terminal row is never re-claimed, so its expiry now
                // marks the end of the failed-delivery retention.
                row.expires_at = retained_until;
                row.gave_up_at = Some(now);
                row.gave_up_reason = Some(reason);
                row.last_error_class = Some(last_error_class);
                row.last_http_status = last_http_status;
                // Pre-POST giveups (SSRF, payload too large) never
                // recorded first/last_attempted_at; use claim time
                // so FailedDelivery has valid timestamps.
                if row.first_attempted_at.is_none() {
                    row.first_attempted_at = Some(row.claimed_at);
                }
                if row.last_attempted_at.is_none() {
                    row.last_attempted_at = Some(now);
                }
            }
            DeliveryOutcome::Abandoned { reason } => {
                row.status = ClaimStatus::Abandoned;
                row.abandoned_reason = Some(reason);
            }
        }
        Ok(())
    }

    async fn sweep_expired_claims(&self) -> Result<u64, A2aStorageError> {
        let now = std::time::SystemTime::now();
        let claims = self.push_delivery_claims.read().await;
        let mut count: u64 = 0;
        for row in claims.values() {
            if matches!(row.status, ClaimStatus::Pending | ClaimStatus::Attempting)
                && row.expires_at < now
            {
                count += 1;
            }
        }
        Ok(count)
    }

    async fn list_reclaimable_claims(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::push::claim::ReclaimableClaim>, A2aStorageError> {
        let now = std::time::SystemTime::now();
        let claims = self.push_delivery_claims.read().await;
        let mut out: Vec<crate::push::claim::ReclaimableClaim> = claims
            .iter()
            .filter_map(|((tenant, task_id, event_sequence, config_id), row)| {
                if !matches!(row.status, ClaimStatus::Pending | ClaimStatus::Attempting) {
                    return None;
                }
                if row.expires_at >= now {
                    return None;
                }
                Some(crate::push::claim::ReclaimableClaim {
                    tenant: tenant.clone(),
                    owner: row.owner.clone(),
                    task_id: task_id.clone(),
                    event_sequence: *event_sequence,
                    config_id: config_id.clone(),
                })
            })
            .collect();
        out.truncate(limit);
        Ok(out)
    }

    async fn record_pending_dispatch(
        &self,
        tenant: &str,
        owner: &str,
        task_id: &str,
        event_sequence: u64,
    ) -> Result<(), A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string(), event_sequence);
        let mut map = self.pending_dispatches.write().await;
        // Idempotent: a repeat record refreshes recorded_at so
        // in-progress redispatches don't trip the staleness threshold.
        map.insert(
            key,
            StoredPendingDispatch {
                owner: owner.to_string(),
                recorded_at: std::time::SystemTime::now(),
            },
        );
        Ok(())
    }

    async fn delete_pending_dispatch(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
    ) -> Result<(), A2aStorageError> {
        let key = (tenant.to_string(), task_id.to_string(), event_sequence);
        let mut map = self.pending_dispatches.write().await;
        map.remove(&key);
        Ok(())
    }

    async fn list_stale_pending_dispatches(
        &self,
        older_than_recorded_at: std::time::SystemTime,
        limit: usize,
    ) -> Result<Vec<crate::push::claim::PendingDispatch>, A2aStorageError> {
        let map = self.pending_dispatches.read().await;
        let mut out: Vec<crate::push::claim::PendingDispatch> = map
            .iter()
            .filter_map(|((tenant, task_id, seq), row)| {
                if row.recorded_at <= older_than_recorded_at {
                    Some(crate::push::claim::PendingDispatch {
                        tenant: tenant.clone(),
                        owner: row.owner.clone(),
                        task_id: task_id.clone(),
                        event_sequence: *seq,
                        recorded_at: row.recorded_at,
                    })
                } else {
                    None
                }
            })
            .collect();
        out.truncate(limit);
        Ok(out)
    }

    async fn list_failed_deliveries(
        &self,
        tenant: &str,
        since: std::time::SystemTime,
        limit: usize,
    ) -> Result<Vec<FailedDelivery>, A2aStorageError> {
        let claims = self.push_delivery_claims.read().await;
        let mut out: Vec<FailedDelivery> = claims
            .iter()
            .filter_map(|((row_tenant, task_id, event_sequence, config_id), row)| {
                if row_tenant != tenant || !matches!(row.status, ClaimStatus::GaveUp) {
                    return None;
                }
                let gave_up_at = row.gave_up_at?;
                if gave_up_at < since {
                    return None;
                }
                Some(FailedDelivery {
                    task_id: task_id.clone(),
                    config_id: config_id.clone(),
                    event_sequence: *event_sequence,
                    first_attempted_at: row.first_attempted_at.unwrap_or(row.claimed_at),
                    last_attempted_at: row.last_attempted_at.unwrap_or(gave_up_at),
                    gave_up_at,
                    delivery_attempt_count: row.delivery_attempt_count,
                    last_http_status: row.last_http_status,
                    last_error_class: row
                        .last_error_class
                        .unwrap_or(DeliveryErrorClass::NetworkError),
                })
            })
            .collect();
        // Newest-first by gave_up_at.
        out.sort_by_key(|r| std::cmp::Reverse(r.gave_up_at));
        out.truncate(limit);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::parity_tests;

    fn storage() -> InMemoryA2aStorage {
        InMemoryA2aStorage::new()
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_create_and_retrieve() {
        parity_tests::test_create_and_retrieve(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_state_machine_enforcement() {
        parity_tests::test_state_machine_enforcement(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_state_rejection() {
        parity_tests::test_terminal_state_rejection(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_tenant_isolation() {
        parity_tests::test_tenant_isolation(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_owner_isolation() {
        parity_tests::test_owner_isolation(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_history_length() {
        parity_tests::test_history_length(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_pagination() {
        parity_tests::test_list_pagination(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_pagination_exact_multiple() {
        parity_tests::test_list_pagination_exact_multiple(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_page_size_bounds() {
        parity_tests::test_list_page_size_bounds(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_status_timestamp_after() {
        parity_tests::test_list_status_timestamp_after(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_filter_by_status() {
        parity_tests::test_list_filter_by_status(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_filter_by_context_id() {
        parity_tests::test_list_filter_by_context_id(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_append_message() {
        parity_tests::test_append_message(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_append_artifact() {
        parity_tests::test_append_artifact(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_task_count() {
        parity_tests::test_task_count(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_crud() {
        parity_tests::test_push_config_crud(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_list_pagination() {
        parity_tests::test_push_config_list_pagination(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_list_pagination_exact_multiple() {
        parity_tests::test_push_config_list_pagination_exact_multiple(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_idempotent_delete() {
        parity_tests::test_push_config_idempotent_delete(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_tenant_isolation() {
        parity_tests::test_push_config_tenant_isolation(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_owner_isolation_mutations() {
        parity_tests::test_owner_isolation_mutations(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_chunk_semantics() {
        parity_tests::test_artifact_chunk_semantics(&storage()).await;
    }

    // Artifact storage separation contract scenarios

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_separation_roundtrip() {
        parity_tests::test_artifact_separation_roundtrip(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_chunks_survive_status_transition() {
        parity_tests::test_artifact_chunks_survive_status_transition(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_removal_via_full_task_write() {
        parity_tests::test_artifact_removal_via_full_task_write(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_orders_by_status_timestamp() {
        parity_tests::test_list_orders_by_status_timestamp(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_include_artifacts_branches() {
        parity_tests::test_list_include_artifacts_branches(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_create_task_with_artifacts() {
        parity_tests::test_create_task_with_artifacts(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_delete_task_removes_artifact_records() {
        parity_tests::test_delete_task_removes_artifact_records(&storage()).await;
    }

    // Event store parity tests

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_append_and_retrieve() {
        parity_tests::test_event_append_and_retrieve(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_monotonic_ordering() {
        parity_tests::test_event_monotonic_ordering(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_per_task_isolation() {
        parity_tests::test_event_per_task_isolation(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_tenant_isolation() {
        parity_tests::test_event_tenant_isolation(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_latest_sequence() {
        parity_tests::test_event_latest_sequence(&storage()).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_empty_task() {
        parity_tests::test_event_empty_task(&storage()).await;
    }

    // Atomic store parity tests

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_create_task_with_events() {
        let s = storage();
        parity_tests::test_atomic_create_task_with_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_update_status_with_events() {
        let s = storage();
        parity_tests::test_atomic_update_status_with_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_read_your_writes_across_traits() {
        let s = storage();
        parity_tests::test_read_your_writes_across_traits(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_status_rejects_invalid_transition() {
        let s = storage();
        parity_tests::test_atomic_status_rejects_invalid_transition(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_update_task_with_events() {
        let s = storage();
        parity_tests::test_atomic_update_task_with_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_terminal_with_new_artifact_in_one_call() {
        let s = storage();
        parity_tests::test_atomic_terminal_with_new_artifact_in_one_call(&s, &s, &s).await;
    }

    // Terminal-write CAS parity tests.

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_cas_single_winner_on_concurrent_terminals() {
        let s = std::sync::Arc::new(storage());
        parity_tests::test_terminal_cas_single_winner_on_concurrent_terminals(
            s.clone(),
            s.clone(),
            s,
        )
        .await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_cas_single_winner_from_submitted_includes_rejected() {
        let s = std::sync::Arc::new(storage());
        parity_tests::test_terminal_cas_single_winner_from_submitted_includes_rejected(
            s.clone(),
            s.clone(),
            s,
        )
        .await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_cas_rejects_sequential_second_terminal() {
        let s = storage();
        parity_tests::test_terminal_cas_rejects_sequential_second_terminal(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_update_task_with_events_rejects_terminal_already_set() {
        let s = storage();
        parity_tests::test_update_task_with_events_rejects_terminal_already_set(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_invalid_transition_distinct_from_terminal_already_set() {
        let s = storage();
        parity_tests::test_invalid_transition_distinct_from_terminal_already_set(&s, &s).await;
    }

    // TTL / retention cleanup parity.

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_survives_within_ttl() {
        let s = storage().with_retention(RetentionConfig::new(3600, 3600));
        parity_tests::test_cleanup_survives_within_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_events_and_tasks_past_ttl() {
        let s = storage().with_retention(RetentionConfig::new(1, 1));
        parity_tests::test_cleanup_reaps_events_and_tasks_past_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_terminal_task_past_ttl() {
        let s = storage().with_retention(RetentionConfig::new(1, 0));
        parity_tests::test_cleanup_reaps_terminal_task_past_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_removes_the_push_configs_of_deleted_tasks() {
        let s = storage().with_retention(RetentionConfig::new(1, 1));
        parity_tests::test_cleanup_removes_the_push_configs_of_deleted_tasks(&s, &s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_sequence_continues_after_a_retained_tasks_events_expire() {
        let s = storage().with_retention(RetentionConfig::new(0, 1));
        parity_tests::test_sequence_continues_after_a_retained_tasks_events_expire(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_only_terminal_tasks() {
        let s = storage().with_retention(RetentionConfig::new(1, 1));
        parity_tests::test_cleanup_reaps_only_terminal_tasks(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_batched_drains_beyond_batch_size() {
        let s = storage().with_retention(RetentionConfig::new(1, 1).with_batch_size(2));
        parity_tests::test_cleanup_batched_drains_beyond_batch_size(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_zero_ttl_keeps_everything() {
        let s = storage().with_retention(RetentionConfig::DISABLED);
        parity_tests::test_cleanup_zero_ttl_keeps_everything(&s, &s, &s).await;
    }

    /// `count` completed tasks in `tenant`, each with one event.
    async fn completed_tasks(s: &InMemoryA2aStorage, tenant: &str, count: usize) {
        for i in 0..count {
            let task = Task::new(
                format!("t{i}"),
                TaskStatus::new(turul_a2a_types::TaskState::Completed),
            );
            s.create_task(tenant, "owner", task).await.unwrap();
            s.append_event(tenant, &format!("t{i}"), an_event())
                .await
                .unwrap();
        }
    }

    fn an_event() -> StreamEvent {
        StreamEvent::StatusUpdate {
            status_update: crate::streaming::StatusUpdatePayload {
                task_id: "t".into(),
                context_id: "c".into(),
                status: serde_json::json!({"state": "TASK_STATE_WORKING"}),
            },
        }
    }

    /// Makes everything stored in `tenant` older than any TTL used here.
    async fn age(s: &InMemoryA2aStorage, tenant: &str) {
        for stored in s.tasks.write().await.values_mut() {
            if stored.tenant == tenant {
                stored.updated_at = "0000000000.000".into();
            }
        }
        let past = Instant::now()
            .checked_sub(Duration::from_secs(10))
            .expect("the clock has run for ten seconds");
        for (key, log) in s.events.write().await.iter_mut() {
            if key.0 == tenant {
                log.iter_mut().for_each(|entry| entry.2 = past);
            }
        }
    }

    async fn event_count(s: &InMemoryA2aStorage) -> usize {
        s.events.read().await.values().map(VecDeque::len).sum()
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn cleanup_releases_the_lock_after_each_batch_of_tasks() {
        let s = storage().with_retention(RetentionConfig::new(5, 0).with_batch_size(2));
        completed_tasks(&s, "a", 10).await;
        age(&s, "a").await;

        let mut sweep = std::pin::pin!(s.cleanup_expired());
        let mut holds = 0;
        let mut left = 10;
        while futures::poll!(sweep.as_mut()).is_pending() {
            holds += 1;
            let now = s.task_count().await.unwrap();
            assert!(left - now <= 2, "removed {} in one hold", left - now);
            left = now;
        }
        assert!(holds >= 5, "ten tasks in twos took {holds} holds");
        assert_eq!(s.task_count().await.unwrap(), 0);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn a_large_batch_size_does_not_lengthen_a_lock_hold() {
        let s = storage().with_retention(RetentionConfig::new(5, 0));
        completed_tasks(&s, "a", 40).await;
        age(&s, "a").await;

        let mut sweep = std::pin::pin!(s.cleanup_expired());
        assert!(futures::poll!(sweep.as_mut()).is_pending());
        assert_eq!(s.task_count().await.unwrap(), 40 - MAX_ROWS_PER_HOLD);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn cleanup_bounds_what_it_examines_in_one_hold_even_when_nothing_expires() {
        let s = storage().with_retention(RetentionConfig::new(5, 0).with_batch_size(2));
        completed_tasks(&s, "a", 10).await;

        let mut sweep = std::pin::pin!(s.cleanup_expired());
        let mut pauses = 0;
        while futures::poll!(sweep.as_mut()).is_pending() {
            pauses += 1;
        }
        assert!(pauses >= 4, "ten tasks in twos, paused {pauses} times");
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn cleanup_drains_a_long_log_in_batches_and_keeps_the_newer_events_in_order() {
        let s = storage().with_retention(RetentionConfig::new(0, 5).with_batch_size(2));
        for _ in 0..5 {
            s.append_event("a", "t", an_event()).await.unwrap();
        }
        age(&s, "a").await;
        for _ in 0..3 {
            s.append_event("a", "t", an_event()).await.unwrap();
        }

        let mut sweep = std::pin::pin!(s.cleanup_expired());
        let mut holds = 0;
        let mut left = 8;
        while futures::poll!(sweep.as_mut()).is_pending() {
            holds += 1;
            let now = event_count(&s).await;
            assert!(left - now <= 2, "removed {} in one hold", left - now);
            left = now;
        }
        assert!(holds >= 2, "five events in twos took {holds} holds");
        let kept: Vec<u64> = s
            .get_events_after("a", "t", 0)
            .await
            .unwrap()
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(kept, [6, 7, 8]);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn cleanup_leaves_another_tenants_fresh_rows_of_the_same_ids() {
        let s = storage().with_retention(RetentionConfig::new(5, 5).with_batch_size(2));
        completed_tasks(&s, "a", 3).await;
        completed_tasks(&s, "b", 3).await;
        age(&s, "a").await;

        assert_eq!(s.cleanup_expired().await.unwrap(), 6);
        for i in 0..3 {
            let id = format!("t{i}");
            assert!(s.get_task("a", &id, "owner", None).await.unwrap().is_none());
            assert!(s.get_task("b", &id, "owner", None).await.unwrap().is_some());
            assert_eq!(s.get_events_after("b", &id, 0).await.unwrap().len(), 1);
        }
    }

    async fn counter_count(s: &InMemoryA2aStorage) -> usize {
        s.event_counters.read().await.len()
    }

    async fn next_sequence(s: &InMemoryA2aStorage, tenant: &str, task_id: &str) -> u64 {
        s.append_event(tenant, task_id, an_event()).await.unwrap()
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn a_retained_task_keeps_its_sequence_after_its_events_expire() {
        let s = storage().with_retention(RetentionConfig::new(0, 5));
        completed_tasks(&s, "a", 1).await;
        age(&s, "a").await;

        s.cleanup_expired().await.unwrap();

        assert_eq!(event_count(&s).await, 0);
        assert_eq!(next_sequence(&s, "a", "t0").await, 2);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn retained_events_keep_the_sequence_after_their_task_expires() {
        let s = storage().with_retention(RetentionConfig::new(5, 0));
        completed_tasks(&s, "a", 1).await;
        age(&s, "a").await;

        s.cleanup_expired().await.unwrap();

        assert_eq!(s.task_count().await.unwrap(), 0);
        assert_eq!(next_sequence(&s, "a", "t0").await, 2);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn the_counter_goes_with_the_last_of_the_task_and_its_events_in_its_own_tenant() {
        let s = storage().with_retention(RetentionConfig::new(5, 5).with_batch_size(2));
        completed_tasks(&s, "a", 5).await;
        completed_tasks(&s, "b", 5).await;
        age(&s, "a").await;

        assert_eq!(
            s.cleanup_expired().await.unwrap(),
            10,
            "counters not counted"
        );

        assert_eq!(counter_count(&s).await, 5);
        for i in 0..5 {
            assert_eq!(s.latest_sequence("b", &format!("t{i}")).await.unwrap(), 1);
        }
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn an_outstanding_delivery_keeps_the_counter() {
        let s = storage().with_retention(RetentionConfig::new(5, 5));
        completed_tasks(&s, "a", 2).await;
        age(&s, "a").await;
        s.record_pending_dispatch("a", "owner", "t0", 1)
            .await
            .unwrap();
        s.claim_delivery("a", "t1", 1, "cfg", "me", "owner", Duration::from_secs(60))
            .await
            .unwrap();

        s.cleanup_expired().await.unwrap();
        assert_eq!(counter_count(&s).await, 2);

        s.delete_pending_dispatch("a", "t0", 1).await.unwrap();
        for claim in s.push_delivery_claims.write().await.values_mut() {
            claim.status = ClaimStatus::Succeeded;
        }
        s.cleanup_expired().await.unwrap();
        assert_eq!(counter_count(&s).await, 0);
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn commits_between_batches_keep_their_sequence() {
        let s = storage().with_retention(RetentionConfig::new(5, 5).with_batch_size(1));
        completed_tasks(&s, "a", 10).await;
        age(&s, "a").await;
        let live = Task::new("live", TaskStatus::new(turul_a2a_types::TaskState::Working));
        s.create_task_with_events("z", "owner", live, vec![an_event()])
            .await
            .unwrap();

        // Polled by hand from this task, so the runtime's budget must not park it
        // between two locks: this task would then wait for the first one.
        let mut sweep = std::pin::pin!(tokio::task::unconstrained(s.cleanup_expired()));
        let mut last = 1;
        while futures::poll!(sweep.as_mut()).is_pending() {
            assert_eq!(next_sequence(&s, "z", "live").await, last + 1);
            last += 1;
        }
        assert!(last > 10, "the live task was appended to between holds");
        assert_eq!(counter_count(&s).await, 1);
        assert_eq!(s.latest_sequence("z", "live").await.unwrap(), last);
    }

    // Cancel-marker parity.

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cancel_marker_roundtrip() {
        let s = storage();
        parity_tests::test_cancel_marker_roundtrip(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_supervisor_list_cancel_requested_parity() {
        let s = storage();
        parity_tests::test_supervisor_list_cancel_requested_parity(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_supervisor_executor_lease_parity() {
        let s = storage();
        parity_tests::test_supervisor_executor_lease_parity(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_supervisor_idle_client_held_parity() {
        let s = storage();
        parity_tests::test_supervisor_idle_client_held_parity(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_owner_isolation() {
        let s = storage();
        parity_tests::test_atomic_owner_isolation(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_tenant_isolation() {
        let s = storage();
        parity_tests::test_atomic_tenant_isolation(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_create_with_empty_events() {
        let s = storage();
        parity_tests::test_atomic_create_with_empty_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_sequence_continuity() {
        let s = storage();
        parity_tests::test_atomic_sequence_continuity(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_concurrent_sequence_integrity() {
        let s = std::sync::Arc::new(storage());
        parity_tests::test_atomic_concurrent_sequence_integrity(s).await;
    }

    // =========================================================
    // A2aPushDeliveryStore parity.
    // =========================================================

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_is_exclusive() {
        let s = storage();
        parity_tests::test_push_claim_is_exclusive(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_expired_is_reclaimable() {
        let s = storage();
        parity_tests::test_push_claim_expired_is_reclaimable(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_outcome_fenced_to_current_claim() {
        let s = storage();
        parity_tests::test_push_outcome_fenced_to_current_claim(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_terminal_succeeded_blocks_reclaim() {
        let s = storage();
        parity_tests::test_push_claim_terminal_succeeded_blocks_reclaim(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_terminal_gaveup_blocks_reclaim() {
        let s = storage();
        parity_tests::test_push_claim_terminal_gaveup_blocks_reclaim(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_failed_deliveries_past_retention() {
        let s = storage();
        parity_tests::test_cleanup_reaps_failed_deliveries_past_retention(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_terminal_abandoned_blocks_reclaim_and_not_listed() {
        let s = storage();
        parity_tests::test_push_claim_terminal_abandoned_blocks_reclaim_and_not_listed(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_attempt_started_advances_count_and_status() {
        let s = storage();
        parity_tests::test_push_attempt_started_advances_count_and_status(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_attempt_started_is_fenced() {
        let s = storage();
        parity_tests::test_push_attempt_started_is_fenced(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_retry_outcome_keeps_claim_open() {
        let s = storage();
        parity_tests::test_push_retry_outcome_keeps_claim_open(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_outcome_idempotent_on_terminal() {
        let s = storage();
        parity_tests::test_push_outcome_idempotent_on_terminal(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_sweep_counts_expired_nonterminal_and_preserves_status() {
        let s = storage();
        parity_tests::test_push_sweep_counts_expired_nonterminal_and_preserves_status(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_list_reclaimable_filters_and_returns_identity() {
        let s = storage();
        parity_tests::test_push_list_reclaimable_filters_and_returns_identity(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_list_failed_filters_and_orders() {
        let s = storage();
        parity_tests::test_push_list_failed_filters_and_orders(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_list_failed_is_tenant_scoped() {
        let s = storage();
        parity_tests::test_push_list_failed_is_tenant_scoped(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_failed_delivery_diagnostics_roundtrip() {
        let s = storage();
        parity_tests::test_push_failed_delivery_diagnostics_roundtrip(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_attempt_started_rejected_after_terminal() {
        let s = storage();
        parity_tests::test_push_attempt_started_rejected_after_terminal(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_outcome_does_not_overwrite_terminal() {
        let s = storage();
        parity_tests::test_push_outcome_does_not_overwrite_terminal(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_concurrent_claim_race() {
        let s = std::sync::Arc::new(storage());
        parity_tests::test_push_concurrent_claim_race(s).await;
    }

    // Atomic pending-dispatch marker parity.

    fn opted_in_storage() -> InMemoryA2aStorage {
        InMemoryA2aStorage::new().with_push_dispatch_enabled(true)
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_written_for_terminal_status() {
        let s = opted_in_storage();
        parity_tests::test_atomic_marker_written_for_terminal_status(&s, &s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_skipped_for_non_terminal_status() {
        let s = opted_in_storage();
        parity_tests::test_atomic_marker_skipped_for_non_terminal_status(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_skipped_for_artifact_event() {
        let s = opted_in_storage();
        parity_tests::test_atomic_marker_skipped_for_artifact_event(&s, &s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_absent_when_opt_in_off() {
        let s = storage(); // default: push_dispatch_enabled=false
        parity_tests::test_atomic_marker_absent_when_opt_in_off(&s, &s, &s).await;
    }

    // Causal-floor eligibility parity.

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_config_registered_at_or_after_event_not_eligible() {
        let s = storage();
        parity_tests::test_config_registered_at_or_after_event_not_eligible(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_late_create_config_stamps_advanced_sequence() {
        let s = storage();
        parity_tests::test_late_create_config_stamps_advanced_sequence(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn no_commit_lands_while_a_config_is_being_stamped() {
        use turul_a2a_types::{Task, TaskState, TaskStatus};
        let s = storage();
        let (tenant, task_id) = ("t-floor", "task-floor");
        let task =
            Task::new(task_id, TaskStatus::new(TaskState::Working)).with_context_id("ctx-floor");
        A2aTaskStorage::create_task(&s, tenant, "owner", task)
            .await
            .expect("seed");

        // Holding the configs stops `create_config` between its read and its insert.
        let configs = s.push_configs.write().await;
        let scope = turul_rt_core::RuntimeHandle::current().scope();
        let creator = s.clone();
        let create = scope.spawn(async move {
            A2aPushNotificationStorage::create_config(
                &creator,
                tenant,
                turul_a2a_proto::TaskPushNotificationConfig {
                    tenant: tenant.into(),
                    id: "cfg".into(),
                    task_id: task_id.into(),
                    url: "https://example.invalid/floor".into(),
                    token: String::new(),
                    authentication: None,
                },
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(s.tasks.try_write().is_err(), "a commit has to wait");

        drop(configs);
        create.await.expect("join").expect("created");
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn a_config_registration_and_a_commit_that_overlap_both_finish() {
        use turul_a2a_types::{Task, TaskState, TaskStatus};
        let s = storage().with_push_dispatch_enabled(true);
        let task = Task::new("task", TaskStatus::new(TaskState::Working)).with_context_id("ctx");
        A2aTaskStorage::create_task(&s, "a", "owner", task)
            .await
            .expect("seed");
        let config = turul_a2a_proto::TaskPushNotificationConfig {
            tenant: "a".into(),
            id: "cfg".into(),
            task_id: "task".into(),
            url: "https://example.invalid/order".into(),
            token: String::new(),
            authentication: None,
        };

        // Holding the tasks queues both: the registration first, then the commit.
        let held = s.tasks.write().await;
        let mut create = std::pin::pin!(A2aPushNotificationStorage::create_config(&s, "a", config));
        let mut commit = std::pin::pin!(s.update_task_status_with_events(
            "a",
            "task",
            "owner",
            TaskStatus::new(TaskState::Completed),
            vec![],
        ));
        assert!(futures::poll!(create.as_mut()).is_pending());
        assert!(futures::poll!(commit.as_mut()).is_pending());
        drop(held);

        let (created, committed) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(create, commit)
        })
        .await
        .expect("neither waits for the other for ever");
        created.expect("created");
        committed.expect("committed");
    }
}
