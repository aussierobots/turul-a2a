//! SQLite storage backend for A2A tasks, push configs, events, and atomic operations.

use async_trait::async_trait;
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};
use turul_a2a_types::{Artifact, Message, Task, TaskState, TaskStatus};

use super::atomic::A2aAtomicStore;
use super::error::A2aStorageError;
use super::event_store::A2aEventStore;
use super::filter::{PushConfigListPage, TaskFilter, TaskListPage};
use super::retention::RetentionConfig;
use super::terminal_cas::{CLIENT_HELD_STATES_SQL, EXECUTOR_HELD_STATES_SQL, TERMINAL_STATES_SQL};
use super::traits::{A2aPushNotificationStorage, A2aTaskStorage};
use crate::push::{
    A2aPushDeliveryStore, AbandonedReason, ClaimStatus, DeliveryClaim, DeliveryErrorClass,
    DeliveryOutcome, FailedDelivery, GaveUpReason,
};
use crate::streaming::StreamEvent;

/// SQLite storage configuration.
#[derive(Debug, Clone)]
pub struct SqliteConfig {
    /// Connection URL of the database.
    pub database_url: String,
    /// Maximum number of pooled connections.
    pub max_connections: u32,
    /// When true, [`SqliteA2aStorage::new`] skips DDL bootstrap and
    /// trusts the operator-provisioned schema. Default `false`
    /// preserves the auto-bootstrap behavior. Stores are not migrated:
    /// a release that changes the schema needs the store re-created
    /// (see CHANGELOG).
    pub assume_schema_initialized: bool,
}

impl Default for SqliteConfig {
    fn default() -> Self {
        Self {
            database_url: "sqlite::memory:".into(),
            max_connections: 5,
            assume_schema_initialized: false,
        }
    }
}

/// SQLite-backed A2A storage.
#[derive(Clone)]
pub struct SqliteA2aStorage {
    pool: SqlitePool,
    /// opt-in — see `InMemoryA2aStorage::push_dispatch_enabled`.
    push_dispatch_enabled: bool,
    /// Age-based retention thresholds applied by `cleanup_expired`.
    /// Zero TTL (the default) disables reaping for that record kind;
    /// tasks are reaped only once terminal.
    retention: RetentionConfig,
}

impl SqliteA2aStorage {
    /// Connects to the database and, unless `assume_schema_initialized` is set, creates the schema.
    ///
    /// # Errors
    ///
    /// Returns `A2aStorageError::DatabaseError` when the connection or schema creation fails.
    pub async fn new(config: SqliteConfig) -> Result<Self, A2aStorageError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(A2aStorageError::DatabaseError(
                "SQLite storage needs a runtime on the Tokio backend".into(),
            ));
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(config.max_connections)
            .connect(&config.database_url)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let storage = Self {
            pool,
            push_dispatch_enabled: false,
            retention: RetentionConfig::DISABLED,
        };
        if !config.assume_schema_initialized {
            storage.create_tables().await?;
        }
        Ok(storage)
    }

    /// Opt in to atomic pending-dispatch marker writes.
    pub fn with_push_dispatch_enabled(mut self, enabled: bool) -> Self {
        self.push_dispatch_enabled = enabled;
        self
    }

    /// Set the age-based retention thresholds used by `cleanup_expired`.
    /// Defaults to disabled (no reaping) when not set.
    pub fn with_retention(mut self, retention: RetentionConfig) -> Self {
        self.retention = retention;
        self
    }

    async fn create_tables(&self) -> Result<(), A2aStorageError> {
        // artifact_manifest lists the task's artifacts in order (a JSON
        // array, possibly empty). The bodies live in a2a_task_artifacts;
        // task_json carries none.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_tasks (
                tenant TEXT NOT NULL DEFAULT '',
                task_id TEXT NOT NULL,
                owner TEXT NOT NULL,
                task_json TEXT NOT NULL,
                context_id TEXT NOT NULL DEFAULT '',
                status_state TEXT NOT NULL DEFAULT '',
                status_timestamp TEXT NOT NULL,
                cancel_requested INTEGER NOT NULL DEFAULT 0,
                latest_event_sequence INTEGER NOT NULL DEFAULT 0,
                lease_expires_at INTEGER,
                artifact_manifest TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (tenant, task_id)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Separated artifact bodies: one row per (tenant, task_id,
        // artifact_id). fingerprint lets a full-task write skip rewriting
        // an unchanged artifact.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_task_artifacts (
                tenant TEXT NOT NULL DEFAULT '',
                task_id TEXT NOT NULL,
                artifact_id TEXT NOT NULL,
                artifact_json TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (tenant, task_id, artifact_id)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_push_configs (
                tenant TEXT NOT NULL DEFAULT '',
                task_id TEXT NOT NULL,
                config_id TEXT NOT NULL,
                config_json TEXT NOT NULL,
                registered_after_event_sequence INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (tenant, task_id, config_id)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Index to make eligibility scans cheap.
        let _ = sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_a2a_push_configs_eligibility \
             ON a2a_push_configs (tenant, task_id, registered_after_event_sequence)",
        )
        .execute(&self.pool)
        .await;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_task_events (
                tenant TEXT NOT NULL DEFAULT '',
                task_id TEXT NOT NULL,
                event_sequence INTEGER NOT NULL,
                event_data TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (tenant, task_id, event_sequence)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Push-delivery claim table. One row per
        // `(tenant, task_id, event_sequence, config_id)` tuple. The
        // status column is the enum Debug form; timestamps are
        // epoch micros for deterministic ordering without TZ ambiguity.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_push_deliveries (
                tenant TEXT NOT NULL,
                task_id TEXT NOT NULL,
                event_sequence INTEGER NOT NULL,
                config_id TEXT NOT NULL,
                claimant TEXT NOT NULL,
                owner TEXT NOT NULL DEFAULT '',
                generation INTEGER NOT NULL,
                claimed_at_micros INTEGER NOT NULL,
                expires_at_micros INTEGER NOT NULL,
                delivery_attempt_count INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                first_attempted_at_micros INTEGER,
                last_attempted_at_micros INTEGER,
                last_http_status INTEGER,
                last_error_class TEXT,
                gave_up_at_micros INTEGER,
                gave_up_reason TEXT,
                abandoned_reason TEXT,
                PRIMARY KEY (tenant, task_id, event_sequence, config_id)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_push_pending_dispatches (
                tenant TEXT NOT NULL,
                task_id TEXT NOT NULL,
                event_sequence INTEGER NOT NULL,
                owner TEXT NOT NULL,
                recorded_at_micros INTEGER NOT NULL,
                PRIMARY KEY (tenant, task_id, event_sequence)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    fn task_to_json(task: &Task) -> Result<String, A2aStorageError> {
        serde_json::to_string(task).map_err(|e| A2aStorageError::SerializationError(e.to_string()))
    }

    fn task_from_json(json: &str) -> Result<Task, A2aStorageError> {
        let proto: turul_a2a_proto::Task = serde_json::from_str(json)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
        Task::try_from(proto).map_err(A2aStorageError::TypeError)
    }

    fn status_state_str(task: &Task) -> &'static str {
        task.status()
            .and_then(|s| s.state().ok())
            .map(TaskState::wire_name)
            .unwrap_or_default()
    }

    /// Serialize a task with its artifact bodies stripped out, returning
    /// the artifact-free JSON blob and the removed artifacts. The blob is
    /// what the separated layout persists in `task_json`.
    fn split_task(
        task: &Task,
    ) -> Result<(String, Vec<turul_a2a_proto::Artifact>), A2aStorageError> {
        let mut proto = task.as_proto().clone();
        let artifacts = std::mem::take(&mut proto.artifacts);
        let stripped = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        Ok((Self::task_to_json(&stripped)?, artifacts))
    }

    /// Execute the artifact writes and deletes of a reconcile plan within
    /// a transaction. The caller stores `plan.manifest` on the task row.
    async fn apply_artifact_plan(
        conn: &mut sqlx::SqliteConnection,
        tenant: &str,
        task_id: &str,
        plan: &super::artifacts::ReconcilePlan,
    ) -> Result<(), A2aStorageError> {
        for (artifact, fingerprint) in &plan.writes {
            let body = super::artifacts::artifact_to_json(artifact)?;
            sqlx::query(
                "INSERT INTO a2a_task_artifacts \
                    (tenant, task_id, artifact_id, artifact_json, fingerprint, updated_at) \
                 VALUES (?, ?, ?, ?, ?, datetime('now')) \
                 ON CONFLICT (tenant, task_id, artifact_id) DO UPDATE SET \
                    artifact_json = excluded.artifact_json, \
                    fingerprint = excluded.fingerprint, \
                    updated_at = datetime('now')",
            )
            .bind(tenant)
            .bind(task_id)
            .bind(&artifact.artifact_id)
            .bind(&body)
            .bind(fingerprint)
            .execute(&mut *conn)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        }
        for artifact_id in &plan.deletes {
            sqlx::query(
                "DELETE FROM a2a_task_artifacts \
                 WHERE tenant = ? AND task_id = ? AND artifact_id = ?",
            )
            .bind(tenant)
            .bind(task_id)
            .bind(artifact_id)
            .execute(&mut *conn)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        }
        Ok(())
    }

    /// Read the stored manifest for a task. A missing row reconciles
    /// against an empty prior set.
    async fn fetch_manifest(
        conn: &mut sqlx::SqliteConnection,
        tenant: &str,
        task_id: &str,
    ) -> Result<Vec<super::artifacts::ManifestEntry>, A2aStorageError> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT artifact_manifest FROM a2a_tasks WHERE tenant = ? AND task_id = ?",
        )
        .bind(tenant)
        .bind(task_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        match row {
            Some((json,)) => super::artifacts::manifest_from_json(&json),
            None => Ok(Vec::new()),
        }
    }

    /// Reassemble a full task from its artifact-free stored blob and its
    /// manifest, fetching the artifact bodies the manifest names.
    async fn rehydrate_task(
        &self,
        tenant: &str,
        task_id: &str,
        blob: &str,
        manifest_json: &str,
    ) -> Result<Task, A2aStorageError> {
        let manifest = super::artifacts::manifest_from_json(manifest_json)?;
        let mut proto: turul_a2a_proto::Task = serde_json::from_str(blob)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
        if !manifest.is_empty() {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT artifact_id, artifact_json FROM a2a_task_artifacts \
                 WHERE tenant = ? AND task_id = ?",
            )
            .bind(tenant)
            .bind(task_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            let mut bodies = std::collections::HashMap::with_capacity(rows.len());
            for (id, body) in rows {
                bodies.insert(id, super::artifacts::artifact_from_json(&body)?);
            }
            proto.artifacts = super::artifacts::rehydrate_in_manifest_order(&manifest, bodies);
        }
        Task::try_from(proto).map_err(A2aStorageError::TypeError)
    }
}

/// The last sequence number a task has used: that of its newest stored event,
/// or the one recorded on the task where retention has since deleted events.
async fn latest_sequence_of<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    tenant: &str,
    task_id: &str,
) -> Result<i64, A2aStorageError> {
    let row: (i64,) = sqlx::query_as(
        "SELECT MAX(
             COALESCE((SELECT MAX(event_sequence) FROM a2a_task_events
                       WHERE tenant = ?1 AND task_id = ?2), 0),
             COALESCE((SELECT latest_event_sequence FROM a2a_tasks
                       WHERE tenant = ?1 AND task_id = ?2), 0))",
    )
    .bind(tenant)
    .bind(task_id)
    .fetch_one(executor)
    .await
    .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
    Ok(row.0)
}

#[async_trait]
impl A2aTaskStorage for SqliteA2aStorage {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    async fn create_task(
        &self,
        tenant: &str,
        owner: &str,
        mut task: Task,
    ) -> Result<Task, A2aStorageError> {
        super::status_time::stamp_status(&mut task, &mut []);
        let (blob, artifacts) = Self::split_task(&task)?;
        let state_str = Self::status_state_str(&task);
        let plan = super::artifacts::reconcile(&artifacts, &[])?;
        let manifest_json = super::artifacts::manifest_to_json(&plan.manifest)?;

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO a2a_tasks (tenant, task_id, owner, task_json, context_id, status_state, status_timestamp, artifact_manifest, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, datetime('now'))",
        )
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .bind(&blob)
        .bind(task.context_id())
        .bind(state_str)
        .bind(super::status_time::sort_key(&task))
        .bind(&manifest_json)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Self::apply_artifact_plan(&mut tx, tenant, task.id(), &plan).await?;
        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(task)
    }

    async fn get_task(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        history_length: Option<i32>,
    ) -> Result<Option<Task>, A2aStorageError> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks \
             WHERE tenant = ? AND task_id = ? AND owner = ?",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        match row {
            Some((json, manifest_json)) => {
                let task = self
                    .rehydrate_task(tenant, task_id, &json, &manifest_json)
                    .await?;
                Ok(Some(super::trim_history(task, history_length)))
            }
            None => Ok(None),
        }
    }

    async fn update_task(
        &self,
        tenant: &str,
        owner: &str,
        mut task: Task,
    ) -> Result<(), A2aStorageError> {
        super::status_time::stamp_status(&mut task, &mut []);
        let (blob, artifacts) = Self::split_task(&task)?;
        let state_str = Self::status_state_str(&task);

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let stored = Self::fetch_manifest(&mut tx, tenant, task.id()).await?;
        let plan = super::artifacts::reconcile(&artifacts, &stored)?;
        let manifest_json = super::artifacts::manifest_to_json(&plan.manifest)?;

        let result = sqlx::query(
            "UPDATE a2a_tasks SET task_json = ?, status_state = ?, status_timestamp = ?, context_id = ?, artifact_manifest = ?, updated_at = datetime('now')
             WHERE tenant = ? AND task_id = ? AND owner = ?",
        )
        .bind(&blob)
        .bind(state_str)
        .bind(super::status_time::sort_key(&task))
        .bind(task.context_id())
        .bind(&manifest_json)
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        if result.rows_affected() == 0 {
            return Err(A2aStorageError::TaskNotFound(task.id().to_string()));
        }
        Self::apply_artifact_plan(&mut tx, tenant, task.id(), &plan).await?;
        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    async fn delete_task(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
    ) -> Result<bool, A2aStorageError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        let result =
            sqlx::query("DELETE FROM a2a_tasks WHERE tenant = ? AND task_id = ? AND owner = ?")
                .bind(tenant)
                .bind(task_id)
                .bind(owner)
                .execute(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        // Remove separated artifact bodies in the same transaction so a
        // recreated task id cannot inherit ghost artifacts.
        sqlx::query("DELETE FROM a2a_task_artifacts WHERE tenant = ? AND task_id = ?")
            .bind(tenant)
            .bind(task_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(true)
    }

    async fn list_tasks(&self, filter: TaskFilter) -> Result<TaskListPage, A2aStorageError> {
        let tenant = filter.tenant.as_deref().unwrap_or("");
        let owner = filter.owner.as_deref().unwrap_or("");
        let page_size = filter.resolved_page_size()?;
        let cursor = filter
            .page_token
            .as_deref()
            .map(super::status_time::decode_cursor)
            .transpose()?;
        let after_key = filter
            .status_timestamp_after
            .as_ref()
            .map(super::status_time::key_of);
        let status = filter.status.map(TaskState::wire_name);

        // The WHERE clause is built from a fixed allow-list of predicates;
        // every value is bound, so no caller input reaches the SQL text.
        let mut conditions = vec!["tenant = ?", "owner = ?"];
        if filter.context_id.is_some() {
            conditions.push("context_id = ?");
        }
        if status.is_some() {
            conditions.push("status_state = ?");
        }
        if after_key.is_some() {
            conditions.push("status_timestamp >= ?");
        }
        let where_clause = conditions.join(" AND ");

        let count_sql = format!("SELECT COUNT(*) FROM a2a_tasks WHERE {where_clause}");
        let mut count_query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(count_sql))
            .bind(tenant)
            .bind(owner);
        if let Some(ref ctx) = filter.context_id {
            count_query = count_query.bind(ctx);
        }
        if let Some(status) = status {
            count_query = count_query.bind(status);
        }
        if let Some(ref after) = after_key {
            count_query = count_query.bind(after);
        }
        let total_size: i64 = count_query
            .fetch_one(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Status timestamp DESC, task_id DESC; the cursor is the last
        // row's (status_timestamp, task_id). One extra row is fetched to
        // tell whether another page follows.
        let cursor_clause = if cursor.is_some() {
            " AND (status_timestamp < ? OR (status_timestamp = ? AND task_id < ?))"
        } else {
            ""
        };
        let select_sql = format!(
            "SELECT task_json, status_timestamp, artifact_manifest, task_id FROM a2a_tasks \
             WHERE {where_clause}{cursor_clause} \
             ORDER BY status_timestamp DESC, task_id DESC LIMIT ?"
        );
        let mut select_query =
            sqlx::query_as::<_, (String, String, String, String)>(sqlx::AssertSqlSafe(select_sql))
                .bind(tenant)
                .bind(owner);
        if let Some(ref ctx) = filter.context_id {
            select_query = select_query.bind(ctx);
        }
        if let Some(status) = status {
            select_query = select_query.bind(status);
        }
        if let Some(ref after) = after_key {
            select_query = select_query.bind(after);
        }
        if let Some((key, id)) = cursor {
            select_query = select_query.bind(key).bind(key).bind(id);
        }
        select_query = select_query.bind(page_size + 1);

        let mut rows: Vec<(String, String, String, String)> = select_query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        let has_more = rows.len() > page_size as usize;
        rows.truncate(page_size as usize);

        // When artifacts are excluded (the default), the artifact-free
        // blob is used as is and no artifact fetch is issued. When
        // artifacts are requested, each row is rehydrated from its
        // records.
        let include_artifacts = filter.include_artifacts.unwrap_or(false);
        let mut tasks: Vec<Task> = Vec::with_capacity(rows.len());
        for (json, _, manifest_json, row_task_id) in &rows {
            let task = if include_artifacts {
                match self
                    .rehydrate_task(tenant, row_task_id, json, manifest_json)
                    .await
                {
                    Ok(t) => t,
                    Err(_) => continue,
                }
            } else {
                match Self::task_from_json(json) {
                    Ok(t) => t,
                    Err(_) => continue,
                }
            };
            tasks.push(super::trim_history(task, filter.history_length));
        }

        let next_page_token = match rows.last() {
            Some((_, key, _, id)) if has_more => super::status_time::encode_cursor(key, id),
            _ => String::new(),
        };

        Ok(TaskListPage {
            tasks,
            next_page_token,
            page_size,
            total_size: total_size as i32,
        })
    }

    async fn update_task_status(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        new_status: TaskStatus,
    ) -> Result<Task, A2aStorageError> {
        // Status transitions operate on the raw, artifact-free stored
        // blob: they never touch artifact records, so a transition is
        // cheap regardless of artifact size. The returned
        // task is rehydrated so callers still observe artifacts.
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks \
             WHERE tenant = ? AND task_id = ? AND owner = ?",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let (blob, manifest_json) =
            row.ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;
        let task = Self::task_from_json(&blob)?;

        let current_state = task
            .status()
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?
            .state()
            .map_err(A2aStorageError::TypeError)?;

        let new_state = new_status.state().map_err(A2aStorageError::TypeError)?;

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

        let mut proto = task.as_proto().clone();
        proto.status = Some(new_status.into_proto());
        let mut updated = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        super::status_time::stamp_status(&mut updated, &mut []);
        let new_blob = Self::task_to_json(&updated)?;
        let state_str = Self::status_state_str(&updated);

        sqlx::query(
            "UPDATE a2a_tasks SET task_json = ?, status_state = ?, status_timestamp = ?, updated_at = datetime('now')
             WHERE tenant = ? AND task_id = ? AND owner = ?",
        )
        .bind(&new_blob)
        .bind(state_str)
        .bind(super::status_time::sort_key(&updated))
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        self.rehydrate_task(tenant, task_id, &new_blob, &manifest_json)
            .await
    }

    async fn append_message(
        &self,
        tenant: &str,
        task_id: &str,
        owner: &str,
        message: Message,
    ) -> Result<(), A2aStorageError> {
        let task = self
            .get_task(tenant, task_id, owner, None)
            .await?
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;

        let mut proto = task.into_proto();
        proto.history.push(message.into_proto());
        let updated = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        self.update_task(tenant, owner, updated).await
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
        let task = self
            .get_task(tenant, task_id, owner, None)
            .await?
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?;

        let mut proto = task.into_proto();
        if append
            && let Some(existing) = proto
                .artifacts
                .iter_mut()
                .find(|a| a.artifact_id == artifact.as_proto().artifact_id)
        {
            existing.parts.extend(artifact.into_proto().parts);
            let updated = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
            return self.update_task(tenant, owner, updated).await;
        }
        proto.artifacts.push(artifact.into_proto());
        let updated = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        self.update_task(tenant, owner, updated).await
    }

    async fn task_count(&self) -> Result<usize, A2aStorageError> {
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM a2a_tasks")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(count.0 as usize)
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
        // Single SQL round-trip: only update if the row exists with this
        // owner AND is non-terminal. rows_affected == 0 requires a second
        // SELECT to classify (not-found/wrong-owner vs terminal).
        let terminal = TERMINAL_STATES_SQL.as_str();
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE a2a_tasks SET cancel_requested = 1
             WHERE tenant = ? AND task_id = ? AND owner = ?
               AND status_state NOT IN ({terminal})"
        )))
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        if result.rows_affected() > 0 {
            return Ok(());
        }

        // Classify the zero-rows case: read the row (ignoring owner) to
        // decide between TaskNotFound and TerminalState.
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT owner, status_state FROM a2a_tasks
             WHERE tenant = ? AND task_id = ?",
        )
        .bind(tenant)
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        match row {
            None => Err(A2aStorageError::TaskNotFound(task_id.to_string())),
            Some((row_owner, _)) if row_owner != owner => {
                // Anti-enumeration: wrong owner surfaces as TaskNotFound.
                Err(A2aStorageError::TaskNotFound(task_id.to_string()))
            }
            Some((_, state_str)) => {
                // Owner matched, so the UPDATE missed because the state is
                // terminal. Anything else means the row changed under us
                // or holds an unknown state name.
                match TaskState::from_wire_name(&state_str) {
                    Some(state) if state.is_terminal() => Err(A2aStorageError::TerminalState {
                        task_id: task_id.to_string(),
                        state,
                    }),
                    _ => Err(A2aStorageError::DatabaseError(format!(
                        "unexpected status_state on set_cancel_requested classify: {state_str}"
                    ))),
                }
            }
        }
    }
}

#[async_trait]
impl crate::storage::A2aCancellationSupervisor for SqliteA2aStorage {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    async fn supervisor_get_cancel_requested(
        &self,
        tenant: &str,
        task_id: &str,
    ) -> Result<bool, A2aStorageError> {
        let terminal = TERMINAL_STATES_SQL.as_str();
        let row: Option<(i64,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT cancel_requested FROM a2a_tasks
             WHERE tenant = ? AND task_id = ?
               AND status_state NOT IN ({terminal})"
        )))
        .bind(tenant)
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(row.map(|(v,)| v != 0).unwrap_or(false))
    }

    async fn supervisor_list_cancel_requested(
        &self,
        tenant: &str,
        task_ids: &[String],
    ) -> Result<Vec<String>, A2aStorageError> {
        if task_ids.is_empty() {
            return Ok(Vec::new());
        }
        // Build an `IN (?,?,?...)` clause of the right width. sqlx does
        // not support Vec binding directly for SQLite; explicit parameter
        // expansion is the supported pattern.
        let placeholders = task_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let terminal = TERMINAL_STATES_SQL.as_str();
        let sql = format!(
            "SELECT task_id FROM a2a_tasks
             WHERE tenant = ? AND task_id IN ({placeholders})
               AND cancel_requested = 1
               AND status_state NOT IN ({terminal})"
        );
        // `placeholders` is a comma-joined list of `?`; no user input
        // ever reaches the SQL string itself (only the bind values).
        let mut query = sqlx::query_as::<_, (String,)>(sqlx::AssertSqlSafe(sql)).bind(tenant);
        for id in task_ids {
            query = query.bind(id);
        }
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    async fn supervisor_renew_executor_leases(
        &self,
        tenant: &str,
        task_ids: &[String],
        expires_at_micros: Option<i64>,
    ) -> Result<(), A2aStorageError> {
        if task_ids.is_empty() {
            return Ok(());
        }
        // Chunked to stay under SQLite's bound-variable limit.
        for chunk in task_ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "UPDATE a2a_tasks SET lease_expires_at = ?
                 WHERE tenant = ? AND task_id IN ({placeholders})"
            );
            // `placeholders` is a comma-joined list of `?`; no user input
            // ever reaches the SQL string itself (only the bind values).
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(expires_at_micros)
                .bind(tenant);
            for id in chunk {
                query = query.bind(id);
            }
            query
                .execute(&self.pool)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        }
        Ok(())
    }

    async fn supervisor_list_expired_executor_leases(
        &self,
        now_micros: i64,
    ) -> Result<Vec<super::traits::SupervisedTask>, A2aStorageError> {
        let held = EXECUTOR_HELD_STATES_SQL.as_str();
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT tenant, task_id, owner, context_id FROM a2a_tasks
                 WHERE status_state IN ({held})
                   AND lease_expires_at IS NOT NULL AND lease_expires_at < ?"
            )))
            .bind(now_micros)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(tenant, task_id, owner, context_id)| {
                super::traits::SupervisedTask::new(tenant, task_id, owner, context_id)
            })
            .collect())
    }

    async fn supervisor_list_idle_client_held_tasks(
        &self,
        status_before_micros: i64,
        limit: usize,
    ) -> Result<Vec<super::traits::SupervisedTask>, A2aStorageError> {
        let held = CLIENT_HELD_STATES_SQL.as_str();
        let before = super::status_time::key_of_micros(status_before_micros);
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT tenant, task_id, owner, context_id FROM a2a_tasks
                 WHERE status_state IN ({held}) AND status_timestamp < ?
                 LIMIT ?"
            )))
            .bind(before)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(tenant, task_id, owner, context_id)| {
                super::traits::SupervisedTask::new(tenant, task_id, owner, context_id)
            })
            .collect())
    }
}

#[async_trait]
impl A2aPushNotificationStorage for SqliteA2aStorage {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    async fn create_config(
        &self,
        tenant: &str,
        mut config: turul_a2a_proto::TaskPushNotificationConfig,
    ) -> Result<turul_a2a_proto::TaskPushNotificationConfig, A2aStorageError> {
        if config.id.is_empty() {
            config.id = uuid::Uuid::now_v7().to_string();
        }
        let json = serde_json::to_string(&config)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        // Causal-floor CAS: read `latest_event_sequence`
        // and INSERT the config row with
        // `registered_after_event_sequence = seq_read` in the SAME
        // transaction, conditional on `latest_event_sequence` still
        // equalling `seq_read`. SQLite serialises writers, so the
        // conditional UPDATE that re-writes `latest_event_sequence`
        // to itself within the tx is a cheap detection: if another
        // writer committed a concurrent event commit between our
        // read and our insert, our follow-up zero-row UPDATE surfaces
        // it as a ConcurrentModification signal; the outer retry loop
        // backs off and re-reads.
        const MAX_ATTEMPTS: u32 = 5;
        let backoffs_ms: [u64; 4] = [10, 50, 250, 1000];
        for attempt in 0..MAX_ATTEMPTS {
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            let latest: Option<(i64,)> = sqlx::query_as(
                "SELECT latest_event_sequence FROM a2a_tasks
                 WHERE tenant = ? AND task_id = ?",
            )
            .bind(tenant)
            .bind(&config.task_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            let seq_read = latest.map(|(s,)| s).unwrap_or(0);

            sqlx::query(
                "INSERT OR REPLACE INTO a2a_push_configs
                    (tenant, task_id, config_id, config_json, registered_after_event_sequence)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(tenant)
            .bind(&config.task_id)
            .bind(&config.id)
            .bind(&json)
            .bind(seq_read)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            // CAS: succeed only if latest_event_sequence still matches
            // what we read. The UPDATE rewrites the same value (idempotent)
            // but the WHERE clause detects a concurrent advance.
            let cas = sqlx::query(
                "UPDATE a2a_tasks SET latest_event_sequence = latest_event_sequence
                 WHERE tenant = ? AND task_id = ? AND latest_event_sequence = ?",
            )
            .bind(tenant)
            .bind(&config.task_id)
            .bind(seq_read)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            // If the task row is missing (seq_read=0, no task yet),
            // cas.rows_affected()=0 is not a CAS loss — it's just
            // "no task row". Accept the insert.
            let task_exists = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM a2a_tasks WHERE tenant = ? AND task_id = ?",
            )
            .bind(tenant)
            .bind(&config.task_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            if task_exists > 0 && cas.rows_affected() == 0 {
                // Concurrent event commit advanced latest_event_sequence.
                // Roll back and retry.
                drop(tx);
                if attempt + 1 >= MAX_ATTEMPTS {
                    return Err(A2aStorageError::CreateConfigCasTimeout {
                        tenant: tenant.into(),
                        task_id: config.task_id.clone(),
                    });
                }
                let ms = backoffs_ms[attempt as usize];
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                continue;
            }

            tx.commit()
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            return Ok(config);
        }
        // Unreachable — loop returns on every path.
        Err(A2aStorageError::CreateConfigCasTimeout {
            tenant: tenant.into(),
            task_id: config.task_id.clone(),
        })
    }

    async fn get_config(
        &self,
        tenant: &str,
        task_id: &str,
        config_id: &str,
    ) -> Result<Option<turul_a2a_proto::TaskPushNotificationConfig>, A2aStorageError> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT config_json FROM a2a_push_configs
             WHERE tenant = ? AND task_id = ? AND config_id = ?",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(config_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        match row {
            Some((json,)) => {
                let config = serde_json::from_str(&json)
                    .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
                Ok(Some(config))
            }
            None => Ok(None),
        }
    }

    async fn list_configs(
        &self,
        tenant: &str,
        task_id: &str,
        page_token: Option<&str>,
        page_size: Option<i32>,
    ) -> Result<PushConfigListPage, A2aStorageError> {
        let page_size = super::filter::push_config_page_size(page_size);

        let (sql, has_token) = if page_token.is_some() {
            (
                "SELECT config_json FROM a2a_push_configs
                 WHERE tenant = ? AND task_id = ? AND config_id > ?
                 ORDER BY config_id LIMIT ?",
                true,
            )
        } else {
            (
                "SELECT config_json FROM a2a_push_configs
                 WHERE tenant = ? AND task_id = ?
                 ORDER BY config_id LIMIT ?",
                false,
            )
        };

        let mut query = sqlx::query_as::<_, (String,)>(sql)
            .bind(tenant)
            .bind(task_id);
        if has_token {
            query = query.bind(page_token.unwrap_or(""));
        }
        // One extra row tells whether another page follows.
        query = query.bind(page_size + 1);

        let mut rows: Vec<(String,)> = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let has_more = rows.len() > page_size as usize;
        rows.truncate(page_size as usize);
        let configs: Vec<turul_a2a_proto::TaskPushNotificationConfig> = rows
            .iter()
            .filter_map(|(json,)| serde_json::from_str(json).ok())
            .collect();

        let next_page_token = if has_more {
            configs.last().map(|c| c.id.clone()).unwrap_or_default()
        } else {
            String::new()
        };

        Ok(PushConfigListPage {
            configs,
            next_page_token,
        })
    }

    async fn delete_config(
        &self,
        tenant: &str,
        task_id: &str,
        config_id: &str,
    ) -> Result<(), A2aStorageError> {
        sqlx::query(
            "DELETE FROM a2a_push_configs WHERE tenant = ? AND task_id = ? AND config_id = ?",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(config_id)
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    async fn list_configs_eligible_at_event(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
        page_token: Option<&str>,
        page_size: Option<i32>,
    ) -> Result<PushConfigListPage, A2aStorageError> {
        let page_size = super::filter::push_config_page_size(page_size);
        let (sql, has_token) = if page_token.is_some() {
            (
                "SELECT config_json FROM a2a_push_configs
                 WHERE tenant = ? AND task_id = ?
                   AND registered_after_event_sequence < ?
                   AND config_id > ?
                 ORDER BY config_id LIMIT ?",
                true,
            )
        } else {
            (
                "SELECT config_json FROM a2a_push_configs
                 WHERE tenant = ? AND task_id = ?
                   AND registered_after_event_sequence < ?
                 ORDER BY config_id LIMIT ?",
                false,
            )
        };

        let mut q = sqlx::query_as::<_, (String,)>(sql)
            .bind(tenant)
            .bind(task_id)
            .bind(event_sequence as i64);
        if has_token {
            q = q.bind(page_token.unwrap_or(""));
        }
        // One extra row tells whether another page follows.
        q = q.bind(page_size + 1);

        let mut rows: Vec<(String,)> = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let has_more = rows.len() > page_size as usize;
        rows.truncate(page_size as usize);
        let configs: Vec<turul_a2a_proto::TaskPushNotificationConfig> = rows
            .iter()
            .filter_map(|(json,)| serde_json::from_str(json).ok())
            .collect();

        let next_page_token = if has_more {
            configs.last().map(|c| c.id.clone()).unwrap_or_default()
        } else {
            String::new()
        };

        Ok(PushConfigListPage {
            configs,
            next_page_token,
        })
    }
}

#[async_trait]
impl A2aEventStore for SqliteA2aStorage {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    async fn append_event(
        &self,
        tenant: &str,
        task_id: &str,
        event: StreamEvent,
    ) -> Result<u64, A2aStorageError> {
        let event_data = serde_json::to_string(&event)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        // Single transaction: allocate sequence + insert event.
        // SQLite single-writer model makes MAX+1 safe.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let seq = latest_sequence_of(&mut *tx, tenant, task_id).await? + 1;

        sqlx::query(
            "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
             VALUES (?, ?, ?, ?)",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(seq)
        .bind(&event_data)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        sqlx::query(
            "UPDATE a2a_tasks SET latest_event_sequence = ?
             WHERE tenant = ? AND task_id = ? AND latest_event_sequence < ?",
        )
        .bind(seq)
        .bind(tenant)
        .bind(task_id)
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        Ok(seq as u64)
    }

    async fn get_events_after(
        &self,
        tenant: &str,
        task_id: &str,
        after_sequence: u64,
    ) -> Result<Vec<(u64, StreamEvent)>, A2aStorageError> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT event_sequence, event_data FROM a2a_task_events
             WHERE tenant = ? AND task_id = ? AND event_sequence > ?
             ORDER BY event_sequence",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(after_sequence as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let mut events = Vec::with_capacity(rows.len());
        for (seq, data) in rows {
            let event: StreamEvent = serde_json::from_str(&data)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
            events.push((seq as u64, event));
        }
        Ok(events)
    }

    async fn latest_sequence(&self, tenant: &str, task_id: &str) -> Result<u64, A2aStorageError> {
        Ok(latest_sequence_of(&self.pool, tenant, task_id).await? as u64)
    }

    async fn cleanup_expired(&self) -> Result<u64, A2aStorageError> {
        // Only terminal tasks past the TTL are reaped; live tasks are
        // never deleted.
        // Timestamps are stored as datetime('now') UTC text, which orders
        // lexicographically, so a textual `<` comparison is correct.
        // Rows are deleted in committed batches so a large backlog does
        // not hold the write lock for the whole sweep; each loop drains
        // its eligible rows.
        let batch = self.retention.batch() as i64;
        let mut deleted: u64 = 0;

        // Failed push deliveries past their retention, independent of
        // the task and event TTLs.
        let now_micros = systime_to_micros(std::time::SystemTime::now());
        loop {
            let n = sqlx::query(
                "DELETE FROM a2a_push_deliveries WHERE rowid IN \
                 (SELECT rowid FROM a2a_push_deliveries \
                  WHERE status = 'GaveUp' AND expires_at_micros < ? LIMIT ?)",
            )
            .bind(now_micros)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?
            .rows_affected();
            deleted += n;
            if n < batch as u64 {
                break;
            }
        }

        if self.retention.event_ttl_seconds > 0 {
            let modifier = format!("-{} seconds", self.retention.event_ttl_seconds);
            loop {
                let n = sqlx::query(
                    "DELETE FROM a2a_task_events WHERE rowid IN \
                     (SELECT rowid FROM a2a_task_events WHERE created_at < datetime('now', ?) LIMIT ?)",
                )
                .bind(&modifier)
                .bind(batch)
                .execute(&self.pool)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?
                .rows_affected();
                deleted += n;
                if n < batch as u64 {
                    break;
                }
            }
        }

        if self.retention.task_ttl_seconds > 0 {
            let modifier = format!("-{} seconds", self.retention.task_ttl_seconds);
            let terminal = TERMINAL_STATES_SQL.as_str();
            loop {
                let n = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM a2a_tasks WHERE rowid IN \
                     (SELECT rowid FROM a2a_tasks WHERE status_state IN ({terminal}) \
                      AND updated_at < datetime('now', ?) LIMIT ?)"
                )))
                .bind(&modifier)
                .bind(batch)
                .execute(&self.pool)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?
                .rows_affected();
                deleted += n;
                if n < batch as u64 {
                    break;
                }
            }

            // Reap artifact bodies orphaned by the task deletions above.
            // Not counted in `deleted`: they are sub-records of tasks
            // already tallied, and the returned total is tasks + events.
            loop {
                let n = sqlx::query(
                    "DELETE FROM a2a_task_artifacts WHERE rowid IN \
                     (SELECT a.rowid FROM a2a_task_artifacts a \
                      LEFT JOIN a2a_tasks t \
                        ON a.tenant = t.tenant AND a.task_id = t.task_id \
                      WHERE t.task_id IS NULL LIMIT ?)",
                )
                .bind(batch)
                .execute(&self.pool)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?
                .rows_affected();
                if n < batch as u64 {
                    break;
                }
            }

            // And the push configs of deleted tasks, once no delivery of
            // them is outstanding. Not counted either.
            loop {
                let n = sqlx::query(
                    "DELETE FROM a2a_push_configs WHERE rowid IN \
                     (SELECT c.rowid FROM a2a_push_configs c WHERE \
                        NOT EXISTS (SELECT 1 FROM a2a_tasks t \
                          WHERE t.tenant = c.tenant AND t.task_id = c.task_id) \
                        AND NOT EXISTS (SELECT 1 FROM a2a_push_pending_dispatches p \
                          WHERE p.tenant = c.tenant AND p.task_id = c.task_id) \
                        AND NOT EXISTS (SELECT 1 FROM a2a_push_deliveries d \
                          WHERE d.tenant = c.tenant AND d.task_id = c.task_id \
                          AND d.status IN ('Pending', 'Attempting')) \
                      LIMIT ?)",
                )
                .bind(batch)
                .execute(&self.pool)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?
                .rows_affected();
                if n < batch as u64 {
                    break;
                }
            }
        }

        Ok(deleted)
    }
}

#[async_trait]
impl A2aAtomicStore for SqliteA2aStorage {
    fn backend_name(&self) -> &'static str {
        "sqlite"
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
        let (blob, artifacts) = Self::split_task(&task)?;
        let state_str = Self::status_state_str(&task);
        let plan = super::artifacts::reconcile(&artifacts, &[])?;
        let manifest_json = super::artifacts::manifest_to_json(&plan.manifest)?;

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Insert task
        sqlx::query(
            "INSERT INTO a2a_tasks (tenant, task_id, owner, task_json, context_id, status_state, status_timestamp, artifact_manifest, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, datetime('now'))",
        )
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .bind(&blob)
        .bind(task.context_id())
        .bind(state_str)
        .bind(super::status_time::sort_key(&task))
        .bind(&manifest_json)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Self::apply_artifact_plan(&mut tx, tenant, task.id(), &plan).await?;

        // Append events with sequence allocation
        let mut sequences = Vec::with_capacity(events.len());
        for event in &events {
            let seq = latest_sequence_of(&mut *tx, tenant, task.id()).await? + 1;

            let event_data = serde_json::to_string(event)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

            sqlx::query(
                "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(tenant)
            .bind(task.id())
            .bind(seq)
            .bind(&event_data)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            sequences.push(seq as u64);
        }

        // maintain latest_event_sequence UNCONDITIONALLY.
        if let Some(&max_seq) = sequences.iter().max() {
            sqlx::query(
                "UPDATE a2a_tasks SET latest_event_sequence = ?
                 WHERE tenant = ? AND task_id = ? AND latest_event_sequence < ?",
            )
            .bind(max_seq as i64)
            .bind(tenant)
            .bind(task.id())
            .bind(max_seq as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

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
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Read current task within transaction. The blob is used raw:
        // status transitions never rewrite artifact records, so the
        // stripped blob stays stripped.
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks \
             WHERE tenant = ? AND task_id = ? AND owner = ?",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let (task, manifest_json) = match row {
            Some((json, manifest_json)) => (Self::task_from_json(&json)?, manifest_json),
            None => return Err(A2aStorageError::TaskNotFound(task_id.to_string())),
        };

        // Validate state machine transition
        let current_state = task
            .status()
            .ok_or_else(|| A2aStorageError::TaskNotFound(task_id.to_string()))?
            .state()
            .map_err(A2aStorageError::TypeError)?;

        let new_state = new_status.state().map_err(A2aStorageError::TypeError)?;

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
        let mut proto = task.as_proto().clone();
        proto.status = Some(new_status.into_proto());
        let mut updated_task = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        super::status_time::stamp_status(&mut updated_task, &mut events);

        let task_json = Self::task_to_json(&updated_task)?;
        let state_str = Self::status_state_str(&updated_task);

        // Terminal-write CAS: the UPDATE's WHERE clause
        // rejects a row whose status_state is already terminal. If rows
        // affected == 0 AFTER we established existence + owner above, a
        // concurrent transaction raced us to commit a terminal first —
        // return TerminalStateAlreadySet (with the current persisted
        // state) and let the transaction roll back; no events persisted.
        let terminal = TERMINAL_STATES_SQL.as_str();
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE a2a_tasks
               SET task_json = ?, status_state = ?, status_timestamp = ?, context_id = ?, updated_at = datetime('now')
             WHERE tenant = ? AND task_id = ? AND owner = ?
               AND status_state NOT IN ({terminal})"
        )))
        .bind(&task_json)
        .bind(state_str)
        .bind(super::status_time::sort_key(&updated_task))
        .bind(updated_task.context_id())
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        if result.rows_affected() == 0 {
            // Concurrent terminal write won. Re-read the now-terminal state
            // for the error. The transaction is dropped without commit.
            let current: Option<(String,)> = sqlx::query_as(
                "SELECT status_state FROM a2a_tasks WHERE tenant = ? AND task_id = ?",
            )
            .bind(tenant)
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            let current_state_str = current
                .map(|(s,)| s)
                .unwrap_or_else(|| "TASK_STATE_UNKNOWN".to_string());
            return Err(A2aStorageError::TerminalStateAlreadySet {
                task_id: task_id.to_string(),
                current_state: current_state_str,
            });
        }

        // Append events and, when the push_dispatch opt-in is on,
        // insert a pending-dispatch marker row for each terminal
        // StatusUpdate in the SAME transaction.
        let mut sequences = Vec::with_capacity(events.len());
        for event in &events {
            let seq = latest_sequence_of(&mut *tx, tenant, task_id).await? + 1;

            let event_data = serde_json::to_string(event)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

            sqlx::query(
                "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(tenant)
            .bind(task_id)
            .bind(seq)
            .bind(&event_data)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            if self.push_dispatch_enabled
                && event.is_terminal()
                && matches!(event, StreamEvent::StatusUpdate { .. })
            {
                // Pending-dispatch optimization: skip the marker write
                // if no push configs exist for the task. A config
                // registered after terminal is not eligible for that
                // terminal event anyway (the
                // `registered_after_event_sequence` eligibility filter
                // excludes it), so skipping is correctness-neutral and
                // avoids steady-state row accumulation on deployments
                // that never register webhooks.
                let config_count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM a2a_push_configs \
                     WHERE tenant = ?1 AND task_id = ?2",
                )
                .bind(tenant)
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

                if config_count > 0 {
                    let now_micros = systime_to_micros(std::time::SystemTime::now());
                    sqlx::query(
                        "INSERT INTO a2a_push_pending_dispatches \
                            (tenant, task_id, event_sequence, owner, recorded_at_micros) \
                         VALUES (?1, ?2, ?3, ?4, ?5) \
                         ON CONFLICT (tenant, task_id, event_sequence) DO UPDATE SET \
                            owner = excluded.owner, \
                            recorded_at_micros = excluded.recorded_at_micros",
                    )
                    .bind(tenant)
                    .bind(task_id)
                    .bind(seq)
                    .bind(owner)
                    .bind(now_micros)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
                }
            }

            sequences.push(seq as u64);
        }

        // maintain latest_event_sequence UNCONDITIONALLY.
        if let Some(&max_seq) = sequences.iter().max() {
            sqlx::query(
                "UPDATE a2a_tasks SET latest_event_sequence = ?
                 WHERE tenant = ? AND task_id = ? AND latest_event_sequence < ?",
            )
            .bind(max_seq as i64)
            .bind(tenant)
            .bind(task_id)
            .bind(max_seq as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // The write kept the blob artifact-free; rehydrate the returned
        // task so callers (push dispatch, yielded-result handlers) observe
        // its artifacts.
        let new_blob = Self::task_to_json(&updated_task)?;
        let rehydrated = self
            .rehydrate_task(tenant, task_id, &new_blob, &manifest_json)
            .await?;
        Ok((rehydrated, sequences))
    }

    async fn update_task_with_events(
        &self,
        tenant: &str,
        owner: &str,
        mut task: Task,
        mut events: Vec<StreamEvent>,
    ) -> Result<Vec<u64>, A2aStorageError> {
        super::status_time::stamp_status(&mut task, &mut events);
        let (blob, artifacts) = Self::split_task(&task)?;
        let state_str = Self::status_state_str(&task);

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let stored = Self::fetch_manifest(&mut tx, tenant, task.id()).await?;
        let plan = super::artifacts::reconcile(&artifacts, &stored)?;
        let manifest_json = super::artifacts::manifest_to_json(&plan.manifest)?;

        // Terminal-preservation CAS: the UPDATE's
        // WHERE clause excludes terminal status_state values. If the
        // persisted row is terminal the update matches zero rows;
        // a follow-up SELECT disambiguates "task missing" vs "already
        // terminal" so the caller gets the right error. Artifact records
        // are reconciled only after the CAS passes, so a rejected write
        // leaves no artifact rows behind.
        let terminal = TERMINAL_STATES_SQL.as_str();
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE a2a_tasks
               SET task_json = ?, status_state = ?, status_timestamp = ?, context_id = ?, artifact_manifest = ?, updated_at = datetime('now')
             WHERE tenant = ? AND task_id = ? AND owner = ?
               AND status_state NOT IN ({terminal})"
        )))
        .bind(&blob)
        .bind(state_str)
        .bind(super::status_time::sort_key(&task))
        .bind(task.context_id())
        .bind(&manifest_json)
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        if result.rows_affected() == 0 {
            // Disambiguate: not-found vs terminal-already-set.
            let current: Option<(String,)> = sqlx::query_as(
                "SELECT status_state FROM a2a_tasks WHERE tenant = ? AND task_id = ? AND owner = ?",
            )
            .bind(tenant)
            .bind(task.id())
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            return match current {
                Some((state,)) => Err(A2aStorageError::TerminalStateAlreadySet {
                    task_id: task.id().to_string(),
                    current_state: state,
                }),
                None => Err(A2aStorageError::TaskNotFound(task.id().to_string())),
            };
        }
        Self::apply_artifact_plan(&mut tx, tenant, task.id(), &plan).await?;

        // Append events
        let mut sequences = Vec::with_capacity(events.len());
        for event in &events {
            let seq = latest_sequence_of(&mut *tx, tenant, task.id()).await? + 1;

            let event_data = serde_json::to_string(event)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

            sqlx::query(
                "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(tenant)
            .bind(task.id())
            .bind(seq)
            .bind(&event_data)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            sequences.push(seq as u64);
        }

        // maintain latest_event_sequence UNCONDITIONALLY.
        if let Some(&max_seq) = sequences.iter().max() {
            sqlx::query(
                "UPDATE a2a_tasks SET latest_event_sequence = ?
                 WHERE tenant = ? AND task_id = ? AND latest_event_sequence < ?",
            )
            .bind(max_seq as i64)
            .bind(tenant)
            .bind(task.id())
            .bind(max_seq as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        Ok(sequences)
    }
}

// ===========================================================================
// A2aPushDeliveryStore
// ===========================================================================

/// Convert `SystemTime` to epoch micros; stored as `INTEGER` so
/// ordering and arithmetic are cheap and deterministic across
/// timezones.
fn systime_to_micros(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

fn micros_to_systime(micros: i64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_micros(micros.max(0) as u64)
}

// Symmetric encoder to `claim_status_from_str`. Currently unused on the
// SQLite path (status writes go through the INSERT/UPDATE SQL column
// values directly rather than a typed formatter) but kept for parity
// with the PostgreSQL and DynamoDB backends so future status-column
// changes have the encoder available.
#[allow(dead_code)]
fn claim_status_to_str(s: ClaimStatus) -> &'static str {
    match s {
        ClaimStatus::Pending => "Pending",
        ClaimStatus::Attempting => "Attempting",
        ClaimStatus::Succeeded => "Succeeded",
        ClaimStatus::GaveUp => "GaveUp",
        ClaimStatus::Abandoned => "Abandoned",
    }
}

fn claim_status_from_str(s: &str) -> Result<ClaimStatus, A2aStorageError> {
    match s {
        "Pending" => Ok(ClaimStatus::Pending),
        "Attempting" => Ok(ClaimStatus::Attempting),
        "Succeeded" => Ok(ClaimStatus::Succeeded),
        "GaveUp" => Ok(ClaimStatus::GaveUp),
        "Abandoned" => Ok(ClaimStatus::Abandoned),
        other => Err(A2aStorageError::DatabaseError(format!(
            "unknown claim status: {other}"
        ))),
    }
}

fn error_class_to_json(c: DeliveryErrorClass) -> String {
    serde_json::to_string(&ErrorClassWire::from(c)).unwrap_or_else(|_| "{}".into())
}

fn error_class_from_json(s: &str) -> Option<DeliveryErrorClass> {
    serde_json::from_str::<ErrorClassWire>(s)
        .ok()
        .map(Into::into)
}

/// Wire shape for persisting `DeliveryErrorClass` without coupling
/// the trait enum to serde. SQLite-local.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "t", content = "s")]
enum ErrorClassWire {
    NetworkError,
    Timeout,
    HttpError4xx(u16),
    HttpError5xx(u16),
    HttpError429,
    SSRFBlocked,
    PayloadTooLarge,
    TlsRejected,
}
impl From<DeliveryErrorClass> for ErrorClassWire {
    fn from(c: DeliveryErrorClass) -> Self {
        match c {
            DeliveryErrorClass::NetworkError => Self::NetworkError,
            DeliveryErrorClass::Timeout => Self::Timeout,
            DeliveryErrorClass::HttpError4xx { status } => Self::HttpError4xx(status),
            DeliveryErrorClass::HttpError5xx { status } => Self::HttpError5xx(status),
            DeliveryErrorClass::HttpError429 => Self::HttpError429,
            DeliveryErrorClass::SSRFBlocked => Self::SSRFBlocked,
            DeliveryErrorClass::PayloadTooLarge => Self::PayloadTooLarge,
            DeliveryErrorClass::TlsRejected => Self::TlsRejected,
        }
    }
}
impl From<ErrorClassWire> for DeliveryErrorClass {
    fn from(w: ErrorClassWire) -> Self {
        match w {
            ErrorClassWire::NetworkError => DeliveryErrorClass::NetworkError,
            ErrorClassWire::Timeout => DeliveryErrorClass::Timeout,
            ErrorClassWire::HttpError4xx(s) => DeliveryErrorClass::HttpError4xx { status: s },
            ErrorClassWire::HttpError5xx(s) => DeliveryErrorClass::HttpError5xx { status: s },
            ErrorClassWire::HttpError429 => DeliveryErrorClass::HttpError429,
            ErrorClassWire::SSRFBlocked => DeliveryErrorClass::SSRFBlocked,
            ErrorClassWire::PayloadTooLarge => DeliveryErrorClass::PayloadTooLarge,
            ErrorClassWire::TlsRejected => DeliveryErrorClass::TlsRejected,
        }
    }
}

fn gave_up_reason_to_str(r: GaveUpReason) -> &'static str {
    match r {
        GaveUpReason::MaxAttemptsExhausted => "MaxAttemptsExhausted",
        GaveUpReason::NonRetryableHttpStatus => "NonRetryableHttpStatus",
        GaveUpReason::SsrfBlocked => "SsrfBlocked",
        GaveUpReason::PayloadTooLarge => "PayloadTooLarge",
        GaveUpReason::TlsRejected => "TlsRejected",
    }
}

fn abandoned_reason_to_str(r: AbandonedReason) -> &'static str {
    match r {
        AbandonedReason::ConfigDeleted => "ConfigDeleted",
        AbandonedReason::TaskDeleted => "TaskDeleted",
        AbandonedReason::NonHttpsUrlInProduction => "NonHttpsUrlInProduction",
    }
}

#[async_trait]
impl A2aPushDeliveryStore for SqliteA2aStorage {
    fn backend_name(&self) -> &'static str {
        "sqlite"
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
        let now = std::time::SystemTime::now();
        let expires_at = now + claim_expiry;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let existing: Option<(
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            String,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<String>,
        )> = sqlx::query_as(
            "SELECT claimant, owner, generation, claimed_at_micros, expires_at_micros, \
                    delivery_attempt_count, status, first_attempted_at_micros, \
                    last_attempted_at_micros, last_http_status, last_error_class \
                 FROM a2a_push_deliveries \
                 WHERE tenant = ?1 AND task_id = ?2 AND event_sequence = ?3 AND config_id = ?4",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(config_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let now_micros = systime_to_micros(now);
        let expires_micros = systime_to_micros(expires_at);

        if let Some((
            _prev_claimant,
            prev_owner,
            prev_gen,
            _prev_claimed,
            prev_expires,
            prev_count,
            prev_status_s,
            prev_first,
            prev_last,
            prev_http,
            prev_err,
        )) = existing
        {
            let prev_status = claim_status_from_str(&prev_status_s)?;
            let is_terminal = matches!(
                prev_status,
                ClaimStatus::Succeeded | ClaimStatus::GaveUp | ClaimStatus::Abandoned
            );
            let still_live = prev_expires > now_micros;
            if is_terminal || still_live {
                return Err(A2aStorageError::ClaimAlreadyHeld {
                    tenant: tenant.to_string(),
                    task_id: task_id.to_string(),
                    event_sequence,
                    config_id: config_id.to_string(),
                });
            }
            // Re-claim. Conditional update: the row must still be in
            // a non-terminal status AND still expired AND at the
            // generation we just read. Without these guards, a
            // stale read followed by a concurrent terminal commit
            // would let the re-claim UPDATE clobber the terminal.
            // Owner is preserved from the original claim — a re-claim
            // is a recovery hand-off, not a new registration.
            let new_gen = prev_gen + 1;
            let update_result = sqlx::query(
                "UPDATE a2a_push_deliveries SET \
                    claimant = ?1, generation = ?2, claimed_at_micros = ?3, \
                    expires_at_micros = ?4, status = 'Pending', \
                    gave_up_at_micros = NULL, gave_up_reason = NULL, abandoned_reason = NULL \
                 WHERE tenant = ?5 AND task_id = ?6 AND event_sequence = ?7 AND config_id = ?8 \
                   AND generation = ?9 AND status IN ('Pending', 'Attempting') \
                   AND expires_at_micros < ?10",
            )
            .bind(claimant)
            .bind(new_gen)
            .bind(now_micros)
            .bind(expires_micros)
            .bind(tenant)
            .bind(task_id)
            .bind(event_sequence as i64)
            .bind(config_id)
            .bind(prev_gen)
            .bind(now_micros)
            .execute(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            if update_result.rows_affected() == 0 {
                // Someone raced us — terminal commit, another
                // re-claim, or a late recovery. From our caller's
                // perspective, the claim is no longer ours to take.
                return Err(A2aStorageError::ClaimAlreadyHeld {
                    tenant: tenant.to_string(),
                    task_id: task_id.to_string(),
                    event_sequence,
                    config_id: config_id.to_string(),
                });
            }
            tx.commit()
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            let _ = (prev_count, prev_first, prev_last, prev_http, prev_err);
            return Ok(DeliveryClaim {
                claimant: claimant.to_string(),
                owner: prev_owner,
                generation: new_gen as u64,
                claimed_at: now,
                delivery_attempt_count: prev_count as u32,
                status: ClaimStatus::Pending,
            });
        }

        // Fresh claim. ON CONFLICT DO NOTHING collapses concurrent
        // fresh inserts into a one-winner race — the loser sees
        // `rows_affected == 0` and returns `ClaimAlreadyHeld`
        // rather than surfacing a UNIQUE constraint violation.
        let result = sqlx::query(
            "INSERT INTO a2a_push_deliveries \
                (tenant, task_id, event_sequence, config_id, claimant, owner, generation, \
                 claimed_at_micros, expires_at_micros, delivery_attempt_count, status) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, 0, 'Pending') \
             ON CONFLICT (tenant, task_id, event_sequence, config_id) DO NOTHING",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(config_id)
        .bind(claimant)
        .bind(owner)
        .bind(now_micros)
        .bind(expires_micros)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        if result.rows_affected() == 0 {
            return Err(A2aStorageError::ClaimAlreadyHeld {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            });
        }
        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        Ok(DeliveryClaim {
            claimant: claimant.to_string(),
            owner: owner.to_string(),
            generation: 1,
            claimed_at: now,
            delivery_attempt_count: 0,
            status: ClaimStatus::Pending,
        })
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
        let now = std::time::SystemTime::now();
        let now_micros = systime_to_micros(now);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        // Conditional update fenced on identity AND non-terminal
        // status: a terminal row is frozen and cannot restart an
        // attempt, so the UPDATE filters to {Pending, Attempting}.
        let result = sqlx::query(
            "UPDATE a2a_push_deliveries SET \
                delivery_attempt_count = delivery_attempt_count + 1, \
                status = CASE WHEN status = 'Pending' THEN 'Attempting' ELSE status END, \
                first_attempted_at_micros = COALESCE(first_attempted_at_micros, ?1), \
                last_attempted_at_micros = ?1 \
             WHERE tenant = ?2 AND task_id = ?3 AND event_sequence = ?4 \
               AND config_id = ?5 AND claimant = ?6 AND generation = ?7 \
               AND status IN ('Pending', 'Attempting')",
        )
        .bind(now_micros)
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(config_id)
        .bind(claimant)
        .bind(claim_generation as i64)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        if result.rows_affected() == 0 {
            return Err(A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            });
        }
        let count: (i64,) = sqlx::query_as(
            "SELECT delivery_attempt_count FROM a2a_push_deliveries \
             WHERE tenant = ?1 AND task_id = ?2 AND event_sequence = ?3 AND config_id = ?4",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(config_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(count.0 as u32)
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
        let now = std::time::SystemTime::now();
        let now_micros = systime_to_micros(now);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Fetch current row to validate identity and idempotency.
        let row: Option<(String, i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT claimant, generation, status, claimed_at_micros \
             FROM a2a_push_deliveries \
             WHERE tenant = ?1 AND task_id = ?2 AND event_sequence = ?3 AND config_id = ?4",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(config_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let (cur_claimant, cur_gen, cur_status_s, cur_claimed) = match row {
            Some(r) => r,
            None => {
                return Err(A2aStorageError::StaleDeliveryClaim {
                    tenant: tenant.to_string(),
                    task_id: task_id.to_string(),
                    event_sequence,
                    config_id: config_id.to_string(),
                });
            }
        };
        if cur_claimant != claimant || cur_gen as u64 != claim_generation {
            return Err(A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            });
        }
        let cur_status = claim_status_from_str(&cur_status_s)?;

        // Terminal-frozen gate: once Succeeded/GaveUp/Abandoned,
        // further outcomes (same terminal OR any other) are silent
        // no-ops. The row is never mutated away from its terminal.
        if matches!(
            cur_status,
            ClaimStatus::Succeeded | ClaimStatus::GaveUp | ClaimStatus::Abandoned
        ) {
            tx.commit()
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            return Ok(());
        }

        match outcome {
            DeliveryOutcome::Succeeded { http_status } => {
                sqlx::query(
                    "UPDATE a2a_push_deliveries SET status = 'Succeeded', \
                        last_http_status = ?1, \
                        first_attempted_at_micros = COALESCE(first_attempted_at_micros, ?2), \
                        last_attempted_at_micros = ?2 \
                     WHERE tenant = ?3 AND task_id = ?4 AND event_sequence = ?5 AND config_id = ?6",
                )
                .bind(http_status as i64)
                .bind(now_micros)
                .bind(tenant)
                .bind(task_id)
                .bind(event_sequence as i64)
                .bind(config_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            }
            DeliveryOutcome::Retry {
                http_status,
                error_class,
                next_attempt_at: _,
            } => {
                sqlx::query(
                    "UPDATE a2a_push_deliveries SET status = 'Attempting', \
                        last_http_status = ?1, last_error_class = ?2, \
                        last_attempted_at_micros = ?3 \
                     WHERE tenant = ?4 AND task_id = ?5 AND event_sequence = ?6 AND config_id = ?7",
                )
                .bind(http_status.map(|s| s as i64))
                .bind(error_class_to_json(error_class))
                .bind(now_micros)
                .bind(tenant)
                .bind(task_id)
                .bind(event_sequence as i64)
                .bind(config_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            }
            DeliveryOutcome::GaveUp {
                reason,
                last_error_class,
                last_http_status,
                retained_until,
            } => {
                // A terminal row is never re-claimed, so its expiry now
                // marks the end of the failed-delivery retention.
                sqlx::query(
                    "UPDATE a2a_push_deliveries SET status = 'GaveUp', \
                        gave_up_at_micros = ?1, gave_up_reason = ?2, \
                        last_error_class = ?3, last_http_status = ?4, \
                        first_attempted_at_micros = COALESCE(first_attempted_at_micros, ?5), \
                        last_attempted_at_micros = COALESCE(last_attempted_at_micros, ?1), \
                        expires_at_micros = ?10 \
                     WHERE tenant = ?6 AND task_id = ?7 AND event_sequence = ?8 AND config_id = ?9",
                )
                .bind(now_micros)
                .bind(gave_up_reason_to_str(reason))
                .bind(error_class_to_json(last_error_class))
                .bind(last_http_status.map(|s| s as i64))
                .bind(cur_claimed.unwrap_or(now_micros))
                .bind(tenant)
                .bind(task_id)
                .bind(event_sequence as i64)
                .bind(config_id)
                .bind(systime_to_micros(retained_until))
                .execute(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            }
            DeliveryOutcome::Abandoned { reason } => {
                sqlx::query(
                    "UPDATE a2a_push_deliveries SET status = 'Abandoned', \
                        abandoned_reason = ?1 \
                     WHERE tenant = ?2 AND task_id = ?3 AND event_sequence = ?4 AND config_id = ?5",
                )
                .bind(abandoned_reason_to_str(reason))
                .bind(tenant)
                .bind(task_id)
                .bind(event_sequence as i64)
                .bind(config_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    async fn sweep_expired_claims(&self) -> Result<u64, A2aStorageError> {
        let now_micros = systime_to_micros(std::time::SystemTime::now());
        let row: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM a2a_push_deliveries \
             WHERE expires_at_micros < ?1 AND status IN ('Pending', 'Attempting')",
        )
        .bind(now_micros)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(row.0.max(0) as u64)
    }

    async fn list_reclaimable_claims(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::push::claim::ReclaimableClaim>, A2aStorageError> {
        let now_micros = systime_to_micros(std::time::SystemTime::now());
        let rows: Vec<(String, String, String, i64, String)> = sqlx::query_as(
            "SELECT tenant, owner, task_id, event_sequence, config_id \
             FROM a2a_push_deliveries \
             WHERE expires_at_micros < ?1 AND status IN ('Pending', 'Attempting') \
             LIMIT ?2",
        )
        .bind(now_micros)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(tenant, owner, task_id, event_sequence, config_id)| {
                crate::push::claim::ReclaimableClaim {
                    tenant,
                    owner,
                    task_id,
                    event_sequence: event_sequence.max(0) as u64,
                    config_id,
                }
            })
            .collect())
    }

    async fn record_pending_dispatch(
        &self,
        tenant: &str,
        owner: &str,
        task_id: &str,
        event_sequence: u64,
    ) -> Result<(), A2aStorageError> {
        let now_micros = systime_to_micros(std::time::SystemTime::now());
        // Idempotent insert-or-refresh: a repeat write on the same
        // tuple updates recorded_at + owner. Using ON CONFLICT DO
        // UPDATE keeps the call cheap for the in-progress dispatch
        // path where the marker may already exist.
        sqlx::query(
            "INSERT INTO a2a_push_pending_dispatches \
                (tenant, task_id, event_sequence, owner, recorded_at_micros) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (tenant, task_id, event_sequence) DO UPDATE SET \
                owner = excluded.owner, \
                recorded_at_micros = excluded.recorded_at_micros",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(owner)
        .bind(now_micros)
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    async fn delete_pending_dispatch(
        &self,
        tenant: &str,
        task_id: &str,
        event_sequence: u64,
    ) -> Result<(), A2aStorageError> {
        sqlx::query(
            "DELETE FROM a2a_push_pending_dispatches \
             WHERE tenant = ?1 AND task_id = ?2 AND event_sequence = ?3",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    async fn list_stale_pending_dispatches(
        &self,
        older_than_recorded_at: std::time::SystemTime,
        limit: usize,
    ) -> Result<Vec<crate::push::claim::PendingDispatch>, A2aStorageError> {
        let cutoff_micros = systime_to_micros(older_than_recorded_at);
        let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
            "SELECT tenant, owner, task_id, event_sequence, recorded_at_micros \
             FROM a2a_push_pending_dispatches \
             WHERE recorded_at_micros <= ?1 \
             LIMIT ?2",
        )
        .bind(cutoff_micros)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(tenant, owner, task_id, event_sequence, recorded_at_micros)| {
                    crate::push::claim::PendingDispatch {
                        tenant,
                        owner,
                        task_id,
                        event_sequence: event_sequence.max(0) as u64,
                        recorded_at: micros_to_systime(recorded_at_micros),
                    }
                },
            )
            .collect())
    }

    async fn list_failed_deliveries(
        &self,
        tenant: &str,
        since: std::time::SystemTime,
        limit: usize,
    ) -> Result<Vec<FailedDelivery>, A2aStorageError> {
        let since_micros = systime_to_micros(since);
        let rows: Vec<(
            String,
            String,
            i64,
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            i64,
            Option<i64>,
            Option<String>,
        )> = sqlx::query_as(
            "SELECT task_id, config_id, event_sequence, claimed_at_micros, \
                    first_attempted_at_micros, last_attempted_at_micros, \
                    gave_up_at_micros, delivery_attempt_count, \
                    last_http_status, last_error_class \
             FROM a2a_push_deliveries \
             WHERE tenant = ?1 AND status = 'GaveUp' AND gave_up_at_micros >= ?2 \
             ORDER BY gave_up_at_micros DESC \
             LIMIT ?3",
        )
        .bind(tenant)
        .bind(since_micros)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());
        for (task_id, config_id, seq, claimed, first, last, gave_up, count, http, err) in rows {
            let gave_up = gave_up.unwrap_or(claimed);
            out.push(FailedDelivery {
                task_id,
                config_id,
                event_sequence: seq.max(0) as u64,
                first_attempted_at: micros_to_systime(first.unwrap_or(claimed)),
                last_attempted_at: micros_to_systime(last.unwrap_or(gave_up)),
                gave_up_at: micros_to_systime(gave_up),
                delivery_attempt_count: count.max(0) as u32,
                last_http_status: http.map(|s| s as u16),
                last_error_class: err
                    .as_deref()
                    .and_then(error_class_from_json)
                    .unwrap_or(DeliveryErrorClass::NetworkError),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::parity_tests;

    async fn storage() -> SqliteA2aStorage {
        // Single-connection in-memory SQLite. The pool is capped at 1 so
        // all queries serialize on one connection — this matches SQLite's
        // actual multi-writer model (one writer at a time) and avoids
        // SQLITE_LOCKED deadlocks on concurrent `BEGIN DEFERRED`
        // transactions. The conditional-UPDATE CAS is still exercised
        // because the test issues multiple SEQUENTIAL tx attempts: once
        // a terminal writer commits, subsequent transactions see the
        // terminal and the conditional UPDATE affects zero rows, returning
        // TerminalStateAlreadySet as required.
        SqliteA2aStorage::new(SqliteConfig {
            database_url: "sqlite::memory:".into(),
            max_connections: 1,
            ..Default::default()
        })
        .await
        .unwrap()
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_create_and_retrieve() {
        parity_tests::test_create_and_retrieve(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_state_machine_enforcement() {
        parity_tests::test_state_machine_enforcement(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_state_rejection() {
        parity_tests::test_terminal_state_rejection(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_tenant_isolation() {
        parity_tests::test_tenant_isolation(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_owner_isolation() {
        parity_tests::test_owner_isolation(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_history_length() {
        parity_tests::test_history_length(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_pagination() {
        parity_tests::test_list_pagination(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_pagination_exact_multiple() {
        parity_tests::test_list_pagination_exact_multiple(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_page_size_bounds() {
        parity_tests::test_list_page_size_bounds(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_status_timestamp_after() {
        parity_tests::test_list_status_timestamp_after(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_filter_by_status() {
        parity_tests::test_list_filter_by_status(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_filter_by_context_id() {
        parity_tests::test_list_filter_by_context_id(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_append_message() {
        parity_tests::test_append_message(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_append_artifact() {
        parity_tests::test_append_artifact(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_task_count() {
        parity_tests::test_task_count(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_owner_isolation_mutations() {
        parity_tests::test_owner_isolation_mutations(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_chunk_semantics() {
        parity_tests::test_artifact_chunk_semantics(&storage().await).await;
    }

    // Artifact storage separation contract scenarios

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_separation_roundtrip() {
        parity_tests::test_artifact_separation_roundtrip(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_chunks_survive_status_transition() {
        parity_tests::test_artifact_chunks_survive_status_transition(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_artifact_removal_via_full_task_write() {
        parity_tests::test_artifact_removal_via_full_task_write(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_orders_by_status_timestamp() {
        parity_tests::test_list_orders_by_status_timestamp(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_list_include_artifacts_branches() {
        parity_tests::test_list_include_artifacts_branches(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_create_task_with_artifacts() {
        parity_tests::test_create_task_with_artifacts(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_delete_task_removes_artifact_records() {
        parity_tests::test_delete_task_removes_artifact_records(&storage().await).await;
    }

    /// Backend shape assertion: artifact bodies live in
    /// a2a_task_artifacts, the task blob carries none, and a status
    /// transition rewrites neither the artifact row nor its timestamp.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_status_transition_does_not_rewrite_artifact_row() {
        let s = storage().await;
        s.create_task("default", "owner", make_task_sep("shape-1", "ctx"))
            .await
            .unwrap();
        s.append_artifact(
            "default",
            "shape-1",
            "owner",
            Artifact::new("art-1", vec![turul_a2a_types::Part::text("body")]),
            false,
            false,
        )
        .await
        .unwrap();

        // The task blob carries no artifact bodies; the manifest is set.
        let (blob, manifest): (String, String) = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks WHERE task_id = 'shape-1'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        let blob_task: turul_a2a_proto::Task = serde_json::from_str(&blob).unwrap();
        assert!(
            blob_task.artifacts.is_empty(),
            "separated layout must not keep artifact bodies in task_json"
        );
        assert_eq!(
            crate::storage::artifacts::manifest_from_json(&manifest)
                .unwrap()
                .len(),
            1,
            "the manifest must list the artifact"
        );

        // The artifact body row exists.
        let (body_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM a2a_task_artifacts WHERE task_id = 'shape-1'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(body_count, 1);

        // Capture the artifact row's updated_at, then transition status.
        let (before,): (String,) = sqlx::query_as(
            "SELECT updated_at FROM a2a_task_artifacts WHERE task_id = 'shape-1' AND artifact_id = 'art-1'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();

        s.update_task_status(
            "default",
            "shape-1",
            "owner",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();

        let (after,): (String,) = sqlx::query_as(
            "SELECT updated_at FROM a2a_task_artifacts WHERE task_id = 'shape-1' AND artifact_id = 'art-1'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(
            before, after,
            "a status transition must not rewrite the artifact row"
        );
    }

    /// The persisted `status_state` is the proto wire name owned by
    /// `TaskState::wire_name`, and `status_timestamp` is the sort key of
    /// the status timestamp recorded on the task.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_persisted_state_is_wire_name() {
        let s = storage().await;
        s.create_task("default", "owner", make_task_sep("wire-1", "ctx"))
            .await
            .unwrap();
        let read = |s: SqliteA2aStorage| async move {
            sqlx::query_as::<_, (String, String)>(
                "SELECT status_state, status_timestamp FROM a2a_tasks WHERE task_id = 'wire-1'",
            )
            .fetch_one(&s.pool)
            .await
            .unwrap()
        };
        assert_eq!(read(s.clone()).await.0, "TASK_STATE_SUBMITTED");

        let working = s
            .update_task_status(
                "default",
                "wire-1",
                "owner",
                TaskStatus::new(TaskState::Working),
            )
            .await
            .unwrap();
        let (state, ts) = read(s.clone()).await;
        assert_eq!(state, "TASK_STATE_WORKING");
        assert_eq!(ts, crate::storage::status_time::sort_key(&working));
        assert!(!ts.is_empty());
    }

    fn make_task_sep(id: &str, ctx: &str) -> Task {
        Task::new(id, TaskStatus::new(TaskState::Submitted)).with_context_id(ctx)
    }

    /// A task row without an artifact manifest (a store this release did
    /// not write) is a storage error, never read as a task whose artifacts
    /// sit inline in `task_json`. The fresh schema cannot hold such a row,
    /// so the test provisions a foreign `a2a_tasks` table with a nullable
    /// manifest column before bootstrapping the rest of the schema.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_task_row_without_manifest_is_storage_error() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE a2a_tasks (
                tenant TEXT NOT NULL DEFAULT '',
                task_id TEXT NOT NULL,
                owner TEXT NOT NULL,
                task_json TEXT NOT NULL,
                context_id TEXT NOT NULL DEFAULT '',
                status_state TEXT NOT NULL DEFAULT '',
                status_timestamp TEXT NOT NULL,
                cancel_requested INTEGER NOT NULL DEFAULT 0,
                latest_event_sequence INTEGER NOT NULL DEFAULT 0,
                artifact_manifest TEXT,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (tenant, task_id)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let s = SqliteA2aStorage {
            pool,
            push_dispatch_enabled: false,
            retention: RetentionConfig::DISABLED,
        };
        s.create_tables().await.unwrap();

        let mut task = make_task_sep("no-manifest-1", "ctx");
        task.push_text_artifact("art-inline", "Result", "inline body");
        sqlx::query(
            "INSERT INTO a2a_tasks (tenant, task_id, owner, task_json, context_id, status_state, status_timestamp) \
             VALUES ('default', 'no-manifest-1', 'owner', ?, 'ctx', 'TASK_STATE_SUBMITTED', '')",
        )
        .bind(SqliteA2aStorage::task_to_json(&task).unwrap())
        .execute(&s.pool)
        .await
        .unwrap();

        assert!(
            s.get_task("default", "no-manifest-1", "owner", None)
                .await
                .is_err(),
            "a manifest-less row must not read as a task"
        );
        assert!(
            s.update_task_status(
                "default",
                "no-manifest-1",
                "owner",
                TaskStatus::new(TaskState::Working),
            )
            .await
            .is_err(),
            "a status transition must not proceed on a manifest-less row"
        );
        assert!(
            s.update_task("default", "owner", task).await.is_err(),
            "a full-task write must not proceed on a manifest-less row"
        );
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_crud() {
        parity_tests::test_push_config_crud(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_idempotent_delete() {
        parity_tests::test_push_config_idempotent_delete(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_tenant_isolation() {
        parity_tests::test_push_config_tenant_isolation(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_list_pagination() {
        parity_tests::test_push_config_list_pagination(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_config_list_pagination_exact_multiple() {
        parity_tests::test_push_config_list_pagination_exact_multiple(&storage().await).await;
    }

    // Event store parity tests

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_append_and_retrieve() {
        parity_tests::test_event_append_and_retrieve(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_monotonic_ordering() {
        parity_tests::test_event_monotonic_ordering(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_per_task_isolation() {
        parity_tests::test_event_per_task_isolation(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_tenant_isolation() {
        parity_tests::test_event_tenant_isolation(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_latest_sequence() {
        parity_tests::test_event_latest_sequence(&storage().await).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_event_empty_task() {
        parity_tests::test_event_empty_task(&storage().await).await;
    }

    // Atomic store parity tests

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_create_task_with_events() {
        let s = storage().await;
        parity_tests::test_atomic_create_task_with_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_concurrent_sequence_integrity() {
        let s = std::sync::Arc::new(storage().await);
        parity_tests::test_atomic_concurrent_sequence_integrity(s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_update_status_with_events() {
        let s = storage().await;
        parity_tests::test_atomic_update_status_with_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_read_your_writes_across_traits() {
        let s = storage().await;
        parity_tests::test_read_your_writes_across_traits(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_status_rejects_invalid_transition() {
        let s = storage().await;
        parity_tests::test_atomic_status_rejects_invalid_transition(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_update_task_with_events() {
        let s = storage().await;
        parity_tests::test_atomic_update_task_with_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_terminal_with_new_artifact_in_one_call() {
        let s = storage().await;
        parity_tests::test_atomic_terminal_with_new_artifact_in_one_call(&s, &s, &s).await;
    }

    // Terminal-write CAS parity tests.

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_cas_single_winner_on_concurrent_terminals() {
        let s = std::sync::Arc::new(storage().await);
        parity_tests::test_terminal_cas_single_winner_on_concurrent_terminals(
            s.clone(),
            s.clone(),
            s,
        )
        .await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_cas_single_winner_from_submitted_includes_rejected() {
        let s = std::sync::Arc::new(storage().await);
        parity_tests::test_terminal_cas_single_winner_from_submitted_includes_rejected(
            s.clone(),
            s.clone(),
            s,
        )
        .await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_terminal_cas_rejects_sequential_second_terminal() {
        let s = storage().await;
        parity_tests::test_terminal_cas_rejects_sequential_second_terminal(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_update_task_with_events_rejects_terminal_already_set() {
        let s = storage().await;
        parity_tests::test_update_task_with_events_rejects_terminal_already_set(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_invalid_transition_distinct_from_terminal_already_set() {
        let s = storage().await;
        parity_tests::test_invalid_transition_distinct_from_terminal_already_set(&s, &s).await;
    }

    // TTL / retention cleanup parity.

    async fn storage_with_retention(retention: RetentionConfig) -> SqliteA2aStorage {
        storage().await.with_retention(retention)
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_survives_within_ttl() {
        let s = storage_with_retention(RetentionConfig::new(3600, 3600)).await;
        parity_tests::test_cleanup_survives_within_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_events_and_tasks_past_ttl() {
        let s = storage_with_retention(RetentionConfig::new(1, 1)).await;
        parity_tests::test_cleanup_reaps_events_and_tasks_past_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_terminal_task_past_ttl() {
        let s = storage_with_retention(RetentionConfig::new(1, 0)).await;
        parity_tests::test_cleanup_reaps_terminal_task_past_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_removes_the_push_configs_of_deleted_tasks() {
        let s = storage_with_retention(RetentionConfig::new(1, 1)).await;
        parity_tests::test_cleanup_removes_the_push_configs_of_deleted_tasks(&s, &s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_sequence_continues_after_a_retained_tasks_events_expire() {
        let s = storage_with_retention(RetentionConfig::new(0, 1)).await;
        parity_tests::test_sequence_continues_after_a_retained_tasks_events_expire(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_only_terminal_tasks() {
        let s = storage_with_retention(RetentionConfig::new(1, 1)).await;
        parity_tests::test_cleanup_reaps_only_terminal_tasks(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_batched_drains_beyond_batch_size() {
        let s = storage_with_retention(RetentionConfig::new(1, 1).with_batch_size(2)).await;
        parity_tests::test_cleanup_batched_drains_beyond_batch_size(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_zero_ttl_keeps_everything() {
        let s = storage_with_retention(RetentionConfig::DISABLED).await;
        parity_tests::test_cleanup_zero_ttl_keeps_everything(&s, &s, &s).await;
    }

    // Cancel-marker parity.

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cancel_marker_roundtrip() {
        let s = storage().await;
        parity_tests::test_cancel_marker_roundtrip(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_supervisor_list_cancel_requested_parity() {
        let s = storage().await;
        parity_tests::test_supervisor_list_cancel_requested_parity(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_supervisor_executor_lease_parity() {
        let s = storage().await;
        parity_tests::test_supervisor_executor_lease_parity(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_supervisor_idle_client_held_parity() {
        let s = storage().await;
        parity_tests::test_supervisor_idle_client_held_parity(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_owner_isolation() {
        let s = storage().await;
        parity_tests::test_atomic_owner_isolation(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_tenant_isolation() {
        let s = storage().await;
        parity_tests::test_atomic_tenant_isolation(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_create_with_empty_events() {
        let s = storage().await;
        parity_tests::test_atomic_create_with_empty_events(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_sequence_continuity() {
        let s = storage().await;
        parity_tests::test_atomic_sequence_continuity(&s, &s).await;
    }

    // =========================================================
    // A2aPushDeliveryStore parity.
    // =========================================================

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_is_exclusive() {
        let s = storage().await;
        parity_tests::test_push_claim_is_exclusive(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_expired_is_reclaimable() {
        let s = storage().await;
        parity_tests::test_push_claim_expired_is_reclaimable(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_outcome_fenced_to_current_claim() {
        let s = storage().await;
        parity_tests::test_push_outcome_fenced_to_current_claim(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_terminal_succeeded_blocks_reclaim() {
        let s = storage().await;
        parity_tests::test_push_claim_terminal_succeeded_blocks_reclaim(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_terminal_gaveup_blocks_reclaim() {
        let s = storage().await;
        parity_tests::test_push_claim_terminal_gaveup_blocks_reclaim(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_failed_deliveries_past_retention() {
        let s = storage().await;
        parity_tests::test_cleanup_reaps_failed_deliveries_past_retention(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_claim_terminal_abandoned_blocks_reclaim_and_not_listed() {
        let s = storage().await;
        parity_tests::test_push_claim_terminal_abandoned_blocks_reclaim_and_not_listed(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_attempt_started_advances_count_and_status() {
        let s = storage().await;
        parity_tests::test_push_attempt_started_advances_count_and_status(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_attempt_started_is_fenced() {
        let s = storage().await;
        parity_tests::test_push_attempt_started_is_fenced(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_retry_outcome_keeps_claim_open() {
        let s = storage().await;
        parity_tests::test_push_retry_outcome_keeps_claim_open(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_outcome_idempotent_on_terminal() {
        let s = storage().await;
        parity_tests::test_push_outcome_idempotent_on_terminal(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_sweep_counts_expired_nonterminal_and_preserves_status() {
        let s = storage().await;
        parity_tests::test_push_sweep_counts_expired_nonterminal_and_preserves_status(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_list_reclaimable_filters_and_returns_identity() {
        let s = storage().await;
        parity_tests::test_push_list_reclaimable_filters_and_returns_identity(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_list_failed_filters_and_orders() {
        let s = storage().await;
        parity_tests::test_push_list_failed_filters_and_orders(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_list_failed_is_tenant_scoped() {
        let s = storage().await;
        parity_tests::test_push_list_failed_is_tenant_scoped(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_failed_delivery_diagnostics_roundtrip() {
        let s = storage().await;
        parity_tests::test_push_failed_delivery_diagnostics_roundtrip(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_attempt_started_rejected_after_terminal() {
        let s = storage().await;
        parity_tests::test_push_attempt_started_rejected_after_terminal(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_outcome_does_not_overwrite_terminal() {
        let s = storage().await;
        parity_tests::test_push_outcome_does_not_overwrite_terminal(&s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_push_concurrent_claim_race() {
        let s = std::sync::Arc::new(storage().await);
        parity_tests::test_push_concurrent_claim_race(s).await;
    }

    // Atomic pending-dispatch marker parity.

    async fn opted_in_storage() -> SqliteA2aStorage {
        storage().await.with_push_dispatch_enabled(true)
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_written_for_terminal_status() {
        let s = opted_in_storage().await;
        parity_tests::test_atomic_marker_written_for_terminal_status(&s, &s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_skipped_for_non_terminal_status() {
        let s = opted_in_storage().await;
        parity_tests::test_atomic_marker_skipped_for_non_terminal_status(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_skipped_for_artifact_event() {
        let s = opted_in_storage().await;
        parity_tests::test_atomic_marker_skipped_for_artifact_event(&s, &s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_atomic_marker_absent_when_opt_in_off() {
        let s = storage().await; // default: push_dispatch_enabled=false
        parity_tests::test_atomic_marker_absent_when_opt_in_off(&s, &s, &s).await;
    }

    // Causal-floor eligibility parity.

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_config_registered_at_or_after_event_not_eligible() {
        let s = storage().await;
        parity_tests::test_config_registered_at_or_after_event_not_eligible(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_late_create_config_stamps_advanced_sequence() {
        let s = storage().await;
        parity_tests::test_late_create_config_stamps_advanced_sequence(&s, &s, &s).await;
    }

    // Opt-in least-privilege bootstrap. When `assume_schema_initialized`
    // is set, new() MUST NOT run any DDL. Steady-state ops then fail
    // loudly because the operator-provisioned schema is absent in this
    // test.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_assume_schema_initialized_skips_ddl() {
        let storage = SqliteA2aStorage::new(SqliteConfig {
            database_url: "sqlite::memory:".into(),
            max_connections: 1,
            assume_schema_initialized: true,
        })
        .await
        .expect("new() must succeed even when DDL is skipped");

        let task = Task::new("t1", TaskStatus::new(TaskState::Submitted));
        let err = storage
            .create_task("default", "owner-a", task)
            .await
            .expect_err("create_task must fail when a2a_tasks does not exist");
        match err {
            A2aStorageError::DatabaseError(msg) => {
                assert!(
                    msg.contains("a2a_tasks") || msg.contains("no such table"),
                    "expected missing-table error, got: {msg}"
                );
            }
            other => panic!("expected DatabaseError, got: {other:?}"),
        }
    }

    // Default (flag unset) preserves the auto-bootstrap path. Same
    // in-memory URL — proves the only difference is the flag.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_default_still_creates_schema() {
        let storage = SqliteA2aStorage::new(SqliteConfig {
            database_url: "sqlite::memory:".into(),
            max_connections: 1,
            assume_schema_initialized: false,
        })
        .await
        .unwrap();

        let task = Task::new("t1", TaskStatus::new(TaskState::Submitted));
        storage
            .create_task("default", "owner-a", task)
            .await
            .expect("default path must auto-create tables");
    }
}
