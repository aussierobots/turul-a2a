//! PostgreSQL storage backend for A2A tasks, push configs, events, and atomic operations.

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgPoolOptions};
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

/// PostgreSQL storage configuration.
#[derive(Debug, Clone)]
pub struct PostgresConfig {
    /// Connection URL of the database.
    pub database_url: String,
    /// Maximum number of pooled connections.
    pub max_connections: u32,
    /// When true, [`PostgresA2aStorage::new`] skips DDL bootstrap (no
    /// `CREATE TABLE`, no `CREATE INDEX`) and trusts
    /// the operator-provisioned schema. Default `false` preserves the
    /// auto-bootstrap behavior. Stores are not migrated: a release that
    /// changes the schema needs the store re-created (see CHANGELOG).
    pub assume_schema_initialized: bool,
}

impl Default for PostgresConfig {
    fn default() -> Self {
        Self {
            database_url: "postgres://localhost/a2a".into(),
            max_connections: 10,
            assume_schema_initialized: false,
        }
    }
}

/// PostgreSQL-backed A2A storage.
#[derive(Clone)]
pub struct PostgresA2aStorage {
    pool: PgPool,
    /// opt-in — see `InMemoryA2aStorage::push_dispatch_enabled`.
    push_dispatch_enabled: bool,
    /// Age-based retention thresholds applied by `cleanup_expired`.
    /// Zero TTL (the default) disables reaping for that record kind.
    retention: RetentionConfig,
}

impl PostgresA2aStorage {
    /// Connects to the database and, unless `assume_schema_initialized` is set, creates the schema.
    ///
    /// # Errors
    ///
    /// Returns `A2aStorageError::DatabaseError` when the connection or schema creation fails.
    pub async fn new(config: PostgresConfig) -> Result<Self, A2aStorageError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(A2aStorageError::DatabaseError(
                "PostgreSQL storage needs a runtime on the Tokio backend".into(),
            ));
        }
        let pool = PgPoolOptions::new()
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
                task_json JSONB NOT NULL,
                context_id TEXT NOT NULL DEFAULT '',
                status_state TEXT NOT NULL DEFAULT '',
                status_timestamp TEXT COLLATE \"C\" NOT NULL,
                cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
                latest_event_sequence BIGINT NOT NULL DEFAULT 0,
                lease_expires_at BIGINT,
                artifact_manifest JSONB NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant, task_id)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_task_artifacts (
                tenant TEXT NOT NULL DEFAULT '',
                task_id TEXT NOT NULL,
                artifact_id TEXT NOT NULL,
                artifact_json JSONB NOT NULL,
                fingerprint TEXT NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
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
                config_json JSONB NOT NULL,
                registered_after_event_sequence BIGINT NOT NULL DEFAULT 0,
                PRIMARY KEY (tenant, task_id, config_id)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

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
                event_sequence BIGINT NOT NULL,
                event_data JSONB NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant, task_id, event_sequence)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // Push-delivery claim table. Same shape as
        // SQLite's backend; BIGINT for epoch micros preserves
        // ordering without timezone ambiguity.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS a2a_push_deliveries (
                tenant TEXT NOT NULL,
                task_id TEXT NOT NULL,
                event_sequence BIGINT NOT NULL,
                config_id TEXT NOT NULL,
                claimant TEXT NOT NULL,
                owner TEXT NOT NULL DEFAULT '',
                generation BIGINT NOT NULL,
                claimed_at_micros BIGINT NOT NULL,
                expires_at_micros BIGINT NOT NULL,
                delivery_attempt_count INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                first_attempted_at_micros BIGINT,
                last_attempted_at_micros BIGINT,
                last_http_status INTEGER,
                last_error_class TEXT,
                gave_up_at_micros BIGINT,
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
                event_sequence BIGINT NOT NULL,
                owner TEXT NOT NULL,
                recorded_at_micros BIGINT NOT NULL,
                PRIMARY KEY (tenant, task_id, event_sequence)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        Ok(())
    }

    fn task_to_json(task: &Task) -> Result<serde_json::Value, A2aStorageError> {
        serde_json::to_value(task).map_err(|e| A2aStorageError::SerializationError(e.to_string()))
    }

    fn task_from_json(json: &serde_json::Value) -> Result<Task, A2aStorageError> {
        let proto: turul_a2a_proto::Task = serde_json::from_value(json.clone())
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
    /// the artifact-free JSONB blob and the removed artifacts.
    fn split_task(
        task: &Task,
    ) -> Result<(serde_json::Value, Vec<turul_a2a_proto::Artifact>), A2aStorageError> {
        let mut proto = task.as_proto().clone();
        let artifacts = std::mem::take(&mut proto.artifacts);
        let stripped = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        Ok((Self::task_to_json(&stripped)?, artifacts))
    }

    /// Execute a reconcile plan's artifact writes and deletes within a
    /// transaction. The caller stores `plan.manifest` on the task row.
    async fn apply_artifact_plan(
        conn: &mut sqlx::PgConnection,
        tenant: &str,
        task_id: &str,
        plan: &super::artifacts::ReconcilePlan,
    ) -> Result<(), A2aStorageError> {
        for (artifact, fingerprint) in &plan.writes {
            let body = serde_json::to_value(artifact)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
            sqlx::query(
                "INSERT INTO a2a_task_artifacts \
                    (tenant, task_id, artifact_id, artifact_json, fingerprint, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, NOW()) \
                 ON CONFLICT (tenant, task_id, artifact_id) DO UPDATE SET \
                    artifact_json = EXCLUDED.artifact_json, \
                    fingerprint = EXCLUDED.fingerprint, \
                    updated_at = NOW()",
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
                 WHERE tenant = $1 AND task_id = $2 AND artifact_id = $3",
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
        conn: &mut sqlx::PgConnection,
        tenant: &str,
        task_id: &str,
    ) -> Result<Vec<super::artifacts::ManifestEntry>, A2aStorageError> {
        let row: Option<(serde_json::Value,)> = sqlx::query_as(
            "SELECT artifact_manifest FROM a2a_tasks WHERE tenant = $1 AND task_id = $2",
        )
        .bind(tenant)
        .bind(task_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        match row {
            Some((value,)) => serde_json::from_value(value)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string())),
            None => Ok(Vec::new()),
        }
    }

    /// Reassemble a full task from its artifact-free stored blob and its
    /// manifest, fetching the artifact bodies the manifest names.
    async fn rehydrate_task(
        &self,
        tenant: &str,
        task_id: &str,
        blob: &serde_json::Value,
        manifest: serde_json::Value,
    ) -> Result<Task, A2aStorageError> {
        let manifest: Vec<super::artifacts::ManifestEntry> = serde_json::from_value(manifest)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
        let mut proto: turul_a2a_proto::Task = serde_json::from_value(blob.clone())
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
        if !manifest.is_empty() {
            let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
                "SELECT artifact_id, artifact_json FROM a2a_task_artifacts \
                 WHERE tenant = $1 AND task_id = $2",
            )
            .bind(tenant)
            .bind(task_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            let mut bodies = std::collections::HashMap::with_capacity(rows.len());
            for (id, body) in rows {
                let artifact = serde_json::from_value(body)
                    .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;
                bodies.insert(id, artifact);
            }
            proto.artifacts = super::artifacts::rehydrate_in_manifest_order(&manifest, bodies);
        }
        Task::try_from(proto).map_err(A2aStorageError::TypeError)
    }
}

/// The last sequence number a task has used: that of its newest stored event,
/// or the one recorded on the task where retention has since deleted events.
async fn latest_sequence_of<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    tenant: &str,
    task_id: &str,
) -> Result<i64, A2aStorageError> {
    let row: (i64,) = sqlx::query_as(
        "SELECT GREATEST(
             COALESCE((SELECT MAX(event_sequence) FROM a2a_task_events
                       WHERE tenant = $1 AND task_id = $2), 0),
             COALESCE((SELECT latest_event_sequence FROM a2a_tasks
                       WHERE tenant = $1 AND task_id = $2), 0))",
    )
    .bind(tenant)
    .bind(task_id)
    .fetch_one(executor)
    .await
    .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
    Ok(row.0)
}

#[async_trait]
impl A2aTaskStorage for PostgresA2aStorage {
    fn backend_name(&self) -> &'static str {
        "postgres"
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
        let manifest = serde_json::to_value(&plan.manifest)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO a2a_tasks (tenant, task_id, owner, task_json, context_id, status_state, artifact_manifest, status_timestamp, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())",
        )
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .bind(&blob)
        .bind(task.context_id())
        .bind(state_str)
        .bind(&manifest)
        .bind(super::status_time::sort_key(&task))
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
        let row: Option<(serde_json::Value, serde_json::Value)> = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks \
             WHERE tenant = $1 AND task_id = $2 AND owner = $3",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        match row {
            Some((json, manifest)) => {
                let task = self
                    .rehydrate_task(tenant, task_id, &json, manifest)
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
        let manifest = serde_json::to_value(&plan.manifest)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        let result = sqlx::query(
            "UPDATE a2a_tasks SET task_json = $1, status_state = $2, context_id = $3, artifact_manifest = $4, status_timestamp = $8, updated_at = NOW()
             WHERE tenant = $5 AND task_id = $6 AND owner = $7",
        )
        .bind(&blob)
        .bind(state_str)
        .bind(task.context_id())
        .bind(&manifest)
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .bind(super::status_time::sort_key(&task))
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
            sqlx::query("DELETE FROM a2a_tasks WHERE tenant = $1 AND task_id = $2 AND owner = $3")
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
        sqlx::query("DELETE FROM a2a_task_artifacts WHERE tenant = $1 AND task_id = $2")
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

        // Filter predicates from a fixed allow-list with numbered
        // placeholders; every value is bound, so no caller input reaches
        // the SQL text. $1 = tenant, $2 = owner.
        let mut where_clause = String::from("tenant = $1 AND owner = $2");
        let mut values: Vec<String> = vec![];
        let mut push = |predicate: &str, value: String| {
            values.push(value);
            where_clause.push_str(&format!(" AND {predicate} ${}", values.len() + 2));
        };
        if let Some(ref ctx) = filter.context_id {
            push("context_id =", ctx.clone());
        }
        if let Some(status) = filter.status {
            push("status_state =", status.wire_name().to_string());
        }
        if let Some(ref after) = filter.status_timestamp_after {
            push("status_timestamp >=", super::status_time::key_of(after));
        }

        let count_sql = format!("SELECT COUNT(*) FROM a2a_tasks WHERE {where_clause}");
        let mut count_query = sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(count_sql))
            .bind(tenant)
            .bind(owner);
        for value in &values {
            count_query = count_query.bind(value);
        }
        let total_size: i64 = count_query
            .fetch_one(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?
            .unwrap_or(0);

        // Status timestamp DESC, task_id DESC; the cursor is the last
        // row's (status_timestamp, task_id). One extra row is fetched to
        // tell whether another page follows.
        let mut next = values.len() + 3;
        let cursor_clause = if cursor.is_some() {
            let clause = format!(
                " AND (status_timestamp < ${next} OR (status_timestamp = ${next} AND task_id < ${}))",
                next + 1
            );
            next += 2;
            clause
        } else {
            String::new()
        };
        let select_sql = format!(
            "SELECT task_json, status_timestamp, artifact_manifest, task_id FROM a2a_tasks \
             WHERE {where_clause}{cursor_clause} \
             ORDER BY status_timestamp DESC, task_id DESC LIMIT ${next}"
        );
        let mut query =
            sqlx::query_as::<_, (serde_json::Value, String, serde_json::Value, String)>(
                sqlx::AssertSqlSafe(select_sql),
            )
            .bind(tenant)
            .bind(owner);
        for value in &values {
            query = query.bind(value);
        }
        if let Some((key, id)) = cursor {
            query = query.bind(key).bind(id);
        }
        query = query.bind(i64::from(page_size) + 1);

        let mut rows: Vec<(serde_json::Value, String, serde_json::Value, String)> = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        let has_more = rows.len() > page_size as usize;
        rows.truncate(page_size as usize);

        // Artifacts are fetched only when requested. Excluded listings
        // never read artifact rows: the stored blobs carry no bodies.
        let include_artifacts = filter.include_artifacts.unwrap_or(false);
        let mut tasks: Vec<Task> = Vec::with_capacity(rows.len());
        for (json, _, manifest, row_task_id) in &rows {
            let task = if include_artifacts {
                match self
                    .rehydrate_task(tenant, row_task_id, json, manifest.clone())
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
        let row: Option<(serde_json::Value, serde_json::Value)> = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks \
             WHERE tenant = $1 AND task_id = $2 AND owner = $3",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let (blob, manifest) =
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
            "UPDATE a2a_tasks SET task_json = $1, status_state = $2, status_timestamp = $6, updated_at = NOW()
             WHERE tenant = $3 AND task_id = $4 AND owner = $5",
        )
        .bind(&new_blob)
        .bind(state_str)
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .bind(super::status_time::sort_key(&updated))
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        self.rehydrate_task(tenant, task_id, &new_blob, manifest)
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
        let count: Option<i64> = sqlx::query_scalar("SELECT COUNT(*) FROM a2a_tasks")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(count.unwrap_or(0) as usize)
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
        let terminal = TERMINAL_STATES_SQL.as_str();
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE a2a_tasks SET cancel_requested = TRUE
             WHERE tenant = $1 AND task_id = $2 AND owner = $3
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

        // Classify zero-rows: not-found / wrong-owner vs terminal.
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT owner, status_state FROM a2a_tasks
             WHERE tenant = $1 AND task_id = $2",
        )
        .bind(tenant)
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        match row {
            None => Err(A2aStorageError::TaskNotFound(task_id.to_string())),
            Some((row_owner, _)) if row_owner != owner => {
                Err(A2aStorageError::TaskNotFound(task_id.to_string()))
            }
            Some((_, state_str)) => match TaskState::from_wire_name(&state_str) {
                Some(state) if state.is_terminal() => Err(A2aStorageError::TerminalState {
                    task_id: task_id.to_string(),
                    state,
                }),
                _ => Err(A2aStorageError::DatabaseError(format!(
                    "unexpected status_state on set_cancel_requested classify: {state_str}"
                ))),
            },
        }
    }
}

#[async_trait]
impl crate::storage::A2aCancellationSupervisor for PostgresA2aStorage {
    fn backend_name(&self) -> &'static str {
        "postgres"
    }

    async fn supervisor_get_cancel_requested(
        &self,
        tenant: &str,
        task_id: &str,
    ) -> Result<bool, A2aStorageError> {
        let terminal = TERMINAL_STATES_SQL.as_str();
        let row: Option<(bool,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT cancel_requested FROM a2a_tasks
             WHERE tenant = $1 AND task_id = $2
               AND status_state NOT IN ({terminal})"
        )))
        .bind(tenant)
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Ok(row.map(|(v,)| v).unwrap_or(false))
    }

    async fn supervisor_list_cancel_requested(
        &self,
        tenant: &str,
        task_ids: &[String],
    ) -> Result<Vec<String>, A2aStorageError> {
        if task_ids.is_empty() {
            return Ok(Vec::new());
        }
        // PostgreSQL supports `= ANY($N)` with array binding — cleaner
        // than dynamic IN-clause expansion.
        let terminal = TERMINAL_STATES_SQL.as_str();
        let rows: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT task_id FROM a2a_tasks
             WHERE tenant = $1 AND task_id = ANY($2)
               AND cancel_requested = TRUE
               AND status_state NOT IN ({terminal})"
        )))
        .bind(tenant)
        .bind(task_ids)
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
        sqlx::query(
            "UPDATE a2a_tasks SET lease_expires_at = $1
             WHERE tenant = $2 AND task_id = ANY($3)",
        )
        .bind(expires_at_micros)
        .bind(tenant)
        .bind(task_ids)
        .execute(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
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
                   AND lease_expires_at IS NOT NULL AND lease_expires_at < $1"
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
                 WHERE status_state IN ({held}) AND status_timestamp < $1
                 LIMIT $2"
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
impl A2aPushNotificationStorage for PostgresA2aStorage {
    fn backend_name(&self) -> &'static str {
        "postgres"
    }

    async fn create_config(
        &self,
        tenant: &str,
        mut config: turul_a2a_proto::TaskPushNotificationConfig,
    ) -> Result<turul_a2a_proto::TaskPushNotificationConfig, A2aStorageError> {
        if config.id.is_empty() {
            config.id = uuid::Uuid::now_v7().to_string();
        }
        let json = serde_json::to_value(&config)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        // Causal-floor CAS: SERIALIZABLE tx reading
        // `latest_event_sequence` and inserting the config with
        // `registered_after_event_sequence = seq_read`. The read locks the
        // task row, because the event writers run at READ COMMITTED and
        // would otherwise go unnoticed: it waits for a commit in progress,
        // then fails with SQLSTATE 40001 and the outer loop retries.
        const MAX_ATTEMPTS: u32 = 5;
        let backoffs_ms: [u64; 4] = [10, 50, 250, 1000];
        for attempt in 0..MAX_ATTEMPTS {
            let mut conn = self
                .pool
                .acquire()
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            sqlx::query("BEGIN ISOLATION LEVEL SERIALIZABLE")
                .execute(&mut *conn)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

            let read_result: Result<Option<i64>, _> = sqlx::query_scalar(
                "SELECT latest_event_sequence FROM a2a_tasks
                 WHERE tenant = $1 AND task_id = $2 FOR SHARE",
            )
            .bind(tenant)
            .bind(&config.task_id)
            .fetch_optional(&mut *conn)
            .await;
            let seq_read = match read_result {
                Ok(r) => r.unwrap_or(0),
                Err(e) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    if is_serialization_failure(&e) && attempt + 1 < MAX_ATTEMPTS {
                        let ms = backoffs_ms[attempt as usize];
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                        continue;
                    }
                    return Err(A2aStorageError::DatabaseError(e.to_string()));
                }
            };

            let insert_result = sqlx::query(
                "INSERT INTO a2a_push_configs
                    (tenant, task_id, config_id, config_json, registered_after_event_sequence)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (tenant, task_id, config_id) DO UPDATE SET
                    config_json = EXCLUDED.config_json,
                    registered_after_event_sequence = EXCLUDED.registered_after_event_sequence",
            )
            .bind(tenant)
            .bind(&config.task_id)
            .bind(&config.id)
            .bind(&json)
            .bind(seq_read)
            .execute(&mut *conn)
            .await;

            let commit_result = match insert_result {
                Ok(_) => sqlx::query("COMMIT").execute(&mut *conn).await,
                Err(e) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    if is_serialization_failure(&e) && attempt + 1 < MAX_ATTEMPTS {
                        let ms = backoffs_ms[attempt as usize];
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                        continue;
                    }
                    return Err(A2aStorageError::DatabaseError(e.to_string()));
                }
            };

            match commit_result {
                Ok(_) => return Ok(config),
                Err(e) => {
                    if is_serialization_failure(&e) && attempt + 1 < MAX_ATTEMPTS {
                        let ms = backoffs_ms[attempt as usize];
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                        continue;
                    }
                    return Err(A2aStorageError::DatabaseError(e.to_string()));
                }
            }
        }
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
        let row: Option<(serde_json::Value,)> = sqlx::query_as(
            "SELECT config_json FROM a2a_push_configs
             WHERE tenant = $1 AND task_id = $2 AND config_id = $3",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(config_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        match row {
            Some((json,)) => {
                let config = serde_json::from_value(json)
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

        // One extra row tells whether another page follows.
        let mut rows: Vec<(serde_json::Value,)> = if let Some(token) = page_token {
            sqlx::query_as(
                "SELECT config_json FROM a2a_push_configs
                 WHERE tenant = $1 AND task_id = $2 AND config_id > $3
                 ORDER BY config_id LIMIT $4",
            )
            .bind(tenant)
            .bind(task_id)
            .bind(token)
            .bind(page_size + 1)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query_as(
                "SELECT config_json FROM a2a_push_configs
                 WHERE tenant = $1 AND task_id = $2
                 ORDER BY config_id LIMIT $3",
            )
            .bind(tenant)
            .bind(task_id)
            .bind(page_size + 1)
            .fetch_all(&self.pool)
            .await
        }
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let has_more = rows.len() > page_size as usize;
        rows.truncate(page_size as usize);
        let configs: Vec<turul_a2a_proto::TaskPushNotificationConfig> = rows
            .iter()
            .filter_map(|(json,)| serde_json::from_value(json.clone()).ok())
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
            "DELETE FROM a2a_push_configs WHERE tenant = $1 AND task_id = $2 AND config_id = $3",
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
                 WHERE tenant = $1 AND task_id = $2
                   AND registered_after_event_sequence < $3
                   AND config_id > $4
                 ORDER BY config_id LIMIT $5",
                true,
            )
        } else {
            (
                "SELECT config_json FROM a2a_push_configs
                 WHERE tenant = $1 AND task_id = $2
                   AND registered_after_event_sequence < $3
                 ORDER BY config_id LIMIT $4",
                false,
            )
        };

        let mut q = sqlx::query_as::<_, (serde_json::Value,)>(sql)
            .bind(tenant)
            .bind(task_id)
            .bind(event_sequence as i64);
        if has_token {
            q = q.bind(page_token.unwrap_or(""));
        }
        // One extra row tells whether another page follows.
        q = q.bind(page_size + 1);

        let mut rows: Vec<(serde_json::Value,)> = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let has_more = rows.len() > page_size as usize;
        rows.truncate(page_size as usize);
        let configs: Vec<turul_a2a_proto::TaskPushNotificationConfig> = rows
            .into_iter()
            .filter_map(|(json,)| serde_json::from_value(json).ok())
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
impl A2aEventStore for PostgresA2aStorage {
    fn backend_name(&self) -> &'static str {
        "postgres"
    }

    async fn append_event(
        &self,
        tenant: &str,
        task_id: &str,
        event: StreamEvent,
    ) -> Result<u64, A2aStorageError> {
        let event_data = serde_json::to_value(&event)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        // MAX+1 alone races under READ COMMITTED: two appenders read the
        // same MAX and collide on the primary key. Lock the task row first,
        // the row every atomic task+event write also updates before it
        // allocates, so all writers to one task allocate in turn.
        sqlx::query("SELECT 1 FROM a2a_tasks WHERE tenant = $1 AND task_id = $2 FOR UPDATE")
            .bind(tenant)
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let seq = latest_sequence_of(&mut *tx, tenant, task_id).await? + 1;

        sqlx::query(
            "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(seq)
        .bind(&event_data)
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        sqlx::query(
            "UPDATE a2a_tasks SET latest_event_sequence = $1
             WHERE tenant = $2 AND task_id = $3 AND latest_event_sequence < $1",
        )
        .bind(seq)
        .bind(tenant)
        .bind(task_id)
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
        let rows: Vec<(i64, serde_json::Value)> = sqlx::query_as(
            "SELECT event_sequence, event_data FROM a2a_task_events
             WHERE tenant = $1 AND task_id = $2 AND event_sequence > $3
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
            let event: StreamEvent = serde_json::from_value(data)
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
        // Rows are deleted in committed batches (each statement
        // autocommits) so a large backlog never holds one long
        // transaction; each loop runs until the eligible rows are drained.
        let batch = self.retention.batch() as i64;
        let mut deleted: u64 = 0;

        // Failed push deliveries past their retention, independent of
        // the task and event TTLs.
        let now_micros = pg_systime_to_micros(std::time::SystemTime::now());
        loop {
            let n = sqlx::query(
                "DELETE FROM a2a_push_deliveries WHERE ctid IN \
                 (SELECT ctid FROM a2a_push_deliveries \
                  WHERE status = 'GaveUp' AND expires_at_micros < $1 LIMIT $2)",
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
            let interval = format!("{} seconds", self.retention.event_ttl_seconds);
            loop {
                let n = sqlx::query(
                    "DELETE FROM a2a_task_events WHERE ctid IN \
                     (SELECT ctid FROM a2a_task_events WHERE created_at < NOW() - $1::interval LIMIT $2)",
                )
                .bind(&interval)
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
            let interval = format!("{} seconds", self.retention.task_ttl_seconds);
            let terminal = TERMINAL_STATES_SQL.as_str();
            loop {
                let n = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM a2a_tasks WHERE ctid IN \
                     (SELECT ctid FROM a2a_tasks WHERE status_state IN ({terminal}) \
                      AND updated_at < NOW() - $1::interval LIMIT $2)"
                )))
                .bind(&interval)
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
                    "DELETE FROM a2a_task_artifacts WHERE ctid IN \
                     (SELECT a.ctid FROM a2a_task_artifacts a \
                      LEFT JOIN a2a_tasks t \
                        ON a.tenant = t.tenant AND a.task_id = t.task_id \
                      WHERE t.task_id IS NULL LIMIT $1)",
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
                    "DELETE FROM a2a_push_configs WHERE ctid IN \
                     (SELECT c.ctid FROM a2a_push_configs c WHERE \
                        NOT EXISTS (SELECT 1 FROM a2a_tasks t \
                          WHERE t.tenant = c.tenant AND t.task_id = c.task_id) \
                        AND NOT EXISTS (SELECT 1 FROM a2a_push_pending_dispatches p \
                          WHERE p.tenant = c.tenant AND p.task_id = c.task_id) \
                        AND NOT EXISTS (SELECT 1 FROM a2a_push_deliveries d \
                          WHERE d.tenant = c.tenant AND d.task_id = c.task_id \
                          AND d.status IN ('Pending', 'Attempting')) \
                      LIMIT $1)",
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
impl A2aAtomicStore for PostgresA2aStorage {
    fn backend_name(&self) -> &'static str {
        "postgres"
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
        let manifest = serde_json::to_value(&plan.manifest)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        sqlx::query(
            "INSERT INTO a2a_tasks (tenant, task_id, owner, task_json, context_id, status_state, artifact_manifest, status_timestamp, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())",
        )
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .bind(&blob)
        .bind(task.context_id())
        .bind(state_str)
        .bind(&manifest)
        .bind(super::status_time::sort_key(&task))
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        Self::apply_artifact_plan(&mut tx, tenant, task.id(), &plan).await?;

        let mut sequences = Vec::with_capacity(events.len());
        for event in &events {
            let seq = latest_sequence_of(&mut *tx, tenant, task.id()).await? + 1;

            let event_data = serde_json::to_value(event)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

            sqlx::query(
                "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
                 VALUES ($1, $2, $3, $4)",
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
                "UPDATE a2a_tasks SET latest_event_sequence = $1
                 WHERE tenant = $2 AND task_id = $3 AND latest_event_sequence < $1",
            )
            .bind(max_seq as i64)
            .bind(tenant)
            .bind(task.id())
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

        // The blob is used raw: status transitions never rewrite artifact
        // records, so the stripped blob stays stripped.
        let row: Option<(serde_json::Value, serde_json::Value)> = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks \
             WHERE tenant = $1 AND task_id = $2 AND owner = $3",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        let (task, manifest_json) = match row {
            Some((json, manifest)) => (Self::task_from_json(&json)?, manifest),
            None => return Err(A2aStorageError::TaskNotFound(task_id.to_string())),
        };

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

        let mut proto = task.as_proto().clone();
        proto.status = Some(new_status.into_proto());
        let mut updated_task = Task::try_from(proto).map_err(A2aStorageError::TypeError)?;
        super::status_time::stamp_status(&mut updated_task, &mut events);

        let task_json = Self::task_to_json(&updated_task)?;
        let state_str = Self::status_state_str(&updated_task);

        // Terminal-write CAS. Under PostgreSQL default
        // isolation (READ COMMITTED), two transactions can both read a
        // non-terminal state from the SELECT above, both pass the state
        // machine check, and both reach the UPDATE. The WHERE clause
        // below rejects a row whose status_state is already terminal at
        // UPDATE time, guaranteeing exactly-one-winner semantics. Row
        // count == 0 after the UPDATE ⇒ another writer committed a
        // terminal first; no events persist (the rollback at end-of-scope
        // discards event inserts below too).
        let terminal = TERMINAL_STATES_SQL.as_str();
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE a2a_tasks
               SET task_json = $1, status_state = $2, context_id = $3, status_timestamp = $7, updated_at = NOW()
             WHERE tenant = $4 AND task_id = $5 AND owner = $6
               AND status_state NOT IN ({terminal})"
        )))
        .bind(&task_json)
        .bind(state_str)
        .bind(updated_task.context_id())
        .bind(tenant)
        .bind(task_id)
        .bind(owner)
        .bind(super::status_time::sort_key(&updated_task))
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        if result.rows_affected() == 0 {
            // Concurrent terminal write won the race. Re-read the
            // now-terminal state for the error; transaction aborts.
            let current: Option<(String,)> = sqlx::query_as(
                "SELECT status_state FROM a2a_tasks WHERE tenant = $1 AND task_id = $2",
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

            let event_data = serde_json::to_value(event)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

            sqlx::query(
                "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
                 VALUES ($1, $2, $3, $4)",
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
                // if no push configs exist for the task. Post-terminal
                // config registrations are not eligible for this event
                // anyway (the `registered_after_event_sequence`
                // eligibility filter excludes them), so the read is
                // correctness-neutral.
                let config_count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM a2a_push_configs \
                     WHERE tenant = $1 AND task_id = $2",
                )
                .bind(tenant)
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

                if config_count > 0 {
                    let now_micros = pg_systime_to_micros(std::time::SystemTime::now());
                    sqlx::query(
                        "INSERT INTO a2a_push_pending_dispatches \
                            (tenant, task_id, event_sequence, owner, recorded_at_micros) \
                         VALUES ($1, $2, $3, $4, $5) \
                         ON CONFLICT (tenant, task_id, event_sequence) DO UPDATE SET \
                            owner = EXCLUDED.owner, \
                            recorded_at_micros = EXCLUDED.recorded_at_micros",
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
                "UPDATE a2a_tasks SET latest_event_sequence = $1
                 WHERE tenant = $2 AND task_id = $3 AND latest_event_sequence < $1",
            )
            .bind(max_seq as i64)
            .bind(tenant)
            .bind(task_id)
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
            .rehydrate_task(tenant, task_id, &new_blob, manifest_json)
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
        let manifest = serde_json::to_value(&plan.manifest)
            .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

        // Terminal-preservation CAS: exclude
        // terminal status_state values. If the persisted row is
        // terminal the update matches zero rows; a follow-up SELECT
        // disambiguates "task missing" vs "already terminal". Artifact
        // records are reconciled only after the CAS passes, so a rejected
        // write leaves no artifact rows behind.
        let terminal = TERMINAL_STATES_SQL.as_str();
        let result = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE a2a_tasks
               SET task_json = $1, status_state = $2, context_id = $3, artifact_manifest = $4, status_timestamp = $8, updated_at = NOW()
             WHERE tenant = $5 AND task_id = $6 AND owner = $7
               AND status_state NOT IN ({terminal})"
        )))
        .bind(&blob)
        .bind(state_str)
        .bind(task.context_id())
        .bind(&manifest)
        .bind(tenant)
        .bind(task.id())
        .bind(owner)
        .bind(super::status_time::sort_key(&task))
        .execute(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        if result.rows_affected() == 0 {
            let current: Option<(String,)> = sqlx::query_as(
                "SELECT status_state FROM a2a_tasks
                 WHERE tenant = $1 AND task_id = $2 AND owner = $3",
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

        let mut sequences = Vec::with_capacity(events.len());
        for event in &events {
            let seq = latest_sequence_of(&mut *tx, tenant, task.id()).await? + 1;

            let event_data = serde_json::to_value(event)
                .map_err(|e| A2aStorageError::SerializationError(e.to_string()))?;

            sqlx::query(
                "INSERT INTO a2a_task_events (tenant, task_id, event_sequence, event_data)
                 VALUES ($1, $2, $3, $4)",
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
                "UPDATE a2a_tasks SET latest_event_sequence = $1
                 WHERE tenant = $2 AND task_id = $3 AND latest_event_sequence < $1",
            )
            .bind(max_seq as i64)
            .bind(tenant)
            .bind(task.id())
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
//
// Shape mirrors the SQLite backend. Epoch micros stored as BIGINT so
// ordering is deterministic and timezone-independent. ClaimStatus,
// GaveUpReason, AbandonedReason serialise to stable string tokens;
// DeliveryErrorClass serialises via a local wire enum.
// ===========================================================================

/// True if this sqlx error surfaces a Postgres serialization failure
/// (SQLSTATE 40001). Used by the create_config CAS retry loop to
/// distinguish a losable race from a hard error.
fn is_serialization_failure(e: &sqlx::Error) -> bool {
    if let Some(db_err) = e.as_database_error()
        && let Some(code) = db_err.code()
    {
        return code == "40001";
    }
    false
}

fn pg_systime_to_micros(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}
fn pg_micros_to_systime(m: i64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_micros(m.max(0) as u64)
}
fn pg_claim_status_to_str(s: ClaimStatus) -> &'static str {
    match s {
        ClaimStatus::Pending => "Pending",
        ClaimStatus::Attempting => "Attempting",
        ClaimStatus::Succeeded => "Succeeded",
        ClaimStatus::GaveUp => "GaveUp",
        ClaimStatus::Abandoned => "Abandoned",
    }
}
fn pg_claim_status_from_str(s: &str) -> Result<ClaimStatus, A2aStorageError> {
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

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "t", content = "s")]
enum PgErrorClassWire {
    NetworkError,
    Timeout,
    HttpError4xx(u16),
    HttpError5xx(u16),
    HttpError429,
    SSRFBlocked,
    PayloadTooLarge,
    TlsRejected,
}
impl From<DeliveryErrorClass> for PgErrorClassWire {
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
impl From<PgErrorClassWire> for DeliveryErrorClass {
    fn from(w: PgErrorClassWire) -> Self {
        match w {
            PgErrorClassWire::NetworkError => DeliveryErrorClass::NetworkError,
            PgErrorClassWire::Timeout => DeliveryErrorClass::Timeout,
            PgErrorClassWire::HttpError4xx(s) => DeliveryErrorClass::HttpError4xx { status: s },
            PgErrorClassWire::HttpError5xx(s) => DeliveryErrorClass::HttpError5xx { status: s },
            PgErrorClassWire::HttpError429 => DeliveryErrorClass::HttpError429,
            PgErrorClassWire::SSRFBlocked => DeliveryErrorClass::SSRFBlocked,
            PgErrorClassWire::PayloadTooLarge => DeliveryErrorClass::PayloadTooLarge,
            PgErrorClassWire::TlsRejected => DeliveryErrorClass::TlsRejected,
        }
    }
}
fn pg_error_class_to_json(c: DeliveryErrorClass) -> String {
    serde_json::to_string(&PgErrorClassWire::from(c)).unwrap_or_else(|_| "{}".into())
}
fn pg_error_class_from_json(s: &str) -> Option<DeliveryErrorClass> {
    serde_json::from_str::<PgErrorClassWire>(s)
        .ok()
        .map(Into::into)
}
fn pg_gave_up_reason_to_str(r: GaveUpReason) -> &'static str {
    match r {
        GaveUpReason::MaxAttemptsExhausted => "MaxAttemptsExhausted",
        GaveUpReason::NonRetryableHttpStatus => "NonRetryableHttpStatus",
        GaveUpReason::SsrfBlocked => "SsrfBlocked",
        GaveUpReason::PayloadTooLarge => "PayloadTooLarge",
        GaveUpReason::TlsRejected => "TlsRejected",
    }
}
fn pg_abandoned_reason_to_str(r: AbandonedReason) -> &'static str {
    match r {
        AbandonedReason::ConfigDeleted => "ConfigDeleted",
        AbandonedReason::TaskDeleted => "TaskDeleted",
        AbandonedReason::NonHttpsUrlInProduction => "NonHttpsUrlInProduction",
    }
}

#[async_trait]
impl A2aPushDeliveryStore for PostgresA2aStorage {
    fn backend_name(&self) -> &'static str {
        "postgres"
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
        let now_micros = pg_systime_to_micros(now);
        let expires_micros = pg_systime_to_micros(now + claim_expiry);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        let existing: Option<(String, i64, i64, i32, String)> = sqlx::query_as(
            "SELECT owner, generation, expires_at_micros, delivery_attempt_count, status \
             FROM a2a_push_deliveries \
             WHERE tenant = $1 AND task_id = $2 AND event_sequence = $3 AND config_id = $4 \
             FOR UPDATE",
        )
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(config_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;

        if let Some((prev_owner, prev_gen, prev_expires, prev_count, prev_status_s)) = existing {
            let prev_status = pg_claim_status_from_str(&prev_status_s)?;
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
            // Re-claim conditional on current state — see the
            // SQLite impl for rationale. Owner is preserved from the
            // original claim (it is a property of the push
            // registration, not the claimant).
            let new_gen = prev_gen + 1;
            let update_result = sqlx::query(
                "UPDATE a2a_push_deliveries SET \
                    claimant = $1, generation = $2, claimed_at_micros = $3, \
                    expires_at_micros = $4, status = 'Pending', \
                    gave_up_at_micros = NULL, gave_up_reason = NULL, abandoned_reason = NULL \
                 WHERE tenant = $5 AND task_id = $6 AND event_sequence = $7 AND config_id = $8 \
                   AND generation = $9 AND status IN ('Pending', 'Attempting') \
                   AND expires_at_micros < $10",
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
            return Ok(DeliveryClaim {
                claimant: claimant.to_string(),
                owner: prev_owner,
                generation: new_gen as u64,
                claimed_at: now,
                delivery_attempt_count: prev_count as u32,
                status: ClaimStatus::Pending,
            });
        }

        // ON CONFLICT DO NOTHING collapses concurrent fresh inserts.
        let result = sqlx::query(
            "INSERT INTO a2a_push_deliveries \
                (tenant, task_id, event_sequence, config_id, claimant, owner, generation, \
                 claimed_at_micros, expires_at_micros, delivery_attempt_count, status) \
             VALUES ($1, $2, $3, $4, $5, $6, 1, $7, $8, 0, 'Pending') \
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
        let now_micros = pg_systime_to_micros(std::time::SystemTime::now());
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        // Fenced on identity AND non-terminal status — terminal rows
        // are frozen and cannot restart an attempt.
        let rows: Option<(i32,)> = sqlx::query_as(
            "UPDATE a2a_push_deliveries SET \
                delivery_attempt_count = delivery_attempt_count + 1, \
                status = CASE WHEN status = 'Pending' THEN 'Attempting' ELSE status END, \
                first_attempted_at_micros = COALESCE(first_attempted_at_micros, $1), \
                last_attempted_at_micros = $1 \
             WHERE tenant = $2 AND task_id = $3 AND event_sequence = $4 \
               AND config_id = $5 AND claimant = $6 AND generation = $7 \
               AND status IN ('Pending', 'Attempting') \
             RETURNING delivery_attempt_count",
        )
        .bind(now_micros)
        .bind(tenant)
        .bind(task_id)
        .bind(event_sequence as i64)
        .bind(config_id)
        .bind(claimant)
        .bind(claim_generation as i64)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        match rows {
            Some((count,)) => {
                tx.commit()
                    .await
                    .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
                Ok(count.max(0) as u32)
            }
            None => Err(A2aStorageError::StaleDeliveryClaim {
                tenant: tenant.to_string(),
                task_id: task_id.to_string(),
                event_sequence,
                config_id: config_id.to_string(),
            }),
        }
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
        let now_micros = pg_systime_to_micros(std::time::SystemTime::now());
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
        let row: Option<(String, i64, String, i64)> = sqlx::query_as(
            "SELECT claimant, generation, status, claimed_at_micros \
             FROM a2a_push_deliveries \
             WHERE tenant = $1 AND task_id = $2 AND event_sequence = $3 AND config_id = $4 \
             FOR UPDATE",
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
        let cur_status = pg_claim_status_from_str(&cur_status_s)?;
        // Terminal-frozen gate: once Succeeded/GaveUp/Abandoned,
        // further outcomes are silent no-ops.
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
                        last_http_status = $1, \
                        first_attempted_at_micros = COALESCE(first_attempted_at_micros, $2), \
                        last_attempted_at_micros = $2 \
                     WHERE tenant = $3 AND task_id = $4 AND event_sequence = $5 AND config_id = $6",
                )
                .bind(http_status as i32)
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
                        last_http_status = $1, last_error_class = $2, \
                        last_attempted_at_micros = $3 \
                     WHERE tenant = $4 AND task_id = $5 AND event_sequence = $6 AND config_id = $7",
                )
                .bind(http_status.map(|s| s as i32))
                .bind(pg_error_class_to_json(error_class))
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
                        gave_up_at_micros = $1, gave_up_reason = $2, \
                        last_error_class = $3, last_http_status = $4, \
                        first_attempted_at_micros = COALESCE(first_attempted_at_micros, $5), \
                        last_attempted_at_micros = COALESCE(last_attempted_at_micros, $1), \
                        expires_at_micros = $10 \
                     WHERE tenant = $6 AND task_id = $7 AND event_sequence = $8 AND config_id = $9",
                )
                .bind(now_micros)
                .bind(pg_gave_up_reason_to_str(reason))
                .bind(pg_error_class_to_json(last_error_class))
                .bind(last_http_status.map(|s| s as i32))
                .bind(cur_claimed)
                .bind(tenant)
                .bind(task_id)
                .bind(event_sequence as i64)
                .bind(config_id)
                .bind(pg_systime_to_micros(retained_until))
                .execute(&mut *tx)
                .await
                .map_err(|e| A2aStorageError::DatabaseError(e.to_string()))?;
            }
            DeliveryOutcome::Abandoned { reason } => {
                sqlx::query(
                    "UPDATE a2a_push_deliveries SET status = 'Abandoned', \
                        abandoned_reason = $1 \
                     WHERE tenant = $2 AND task_id = $3 AND event_sequence = $4 AND config_id = $5",
                )
                .bind(pg_abandoned_reason_to_str(reason))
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
        let _ = pg_claim_status_to_str(ClaimStatus::Pending); // silence unused warning on helper
        Ok(())
    }

    async fn sweep_expired_claims(&self) -> Result<u64, A2aStorageError> {
        let now_micros = pg_systime_to_micros(std::time::SystemTime::now());
        let row: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM a2a_push_deliveries \
             WHERE expires_at_micros < $1 AND status IN ('Pending', 'Attempting')",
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
        let now_micros = pg_systime_to_micros(std::time::SystemTime::now());
        let rows: Vec<(String, String, String, i64, String)> = sqlx::query_as(
            "SELECT tenant, owner, task_id, event_sequence, config_id \
             FROM a2a_push_deliveries \
             WHERE expires_at_micros < $1 AND status IN ('Pending', 'Attempting') \
             LIMIT $2",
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
        let now_micros = pg_systime_to_micros(std::time::SystemTime::now());
        sqlx::query(
            "INSERT INTO a2a_push_pending_dispatches \
                (tenant, task_id, event_sequence, owner, recorded_at_micros) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (tenant, task_id, event_sequence) DO UPDATE SET \
                owner = EXCLUDED.owner, \
                recorded_at_micros = EXCLUDED.recorded_at_micros",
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
             WHERE tenant = $1 AND task_id = $2 AND event_sequence = $3",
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
        let cutoff = pg_systime_to_micros(older_than_recorded_at);
        let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
            "SELECT tenant, owner, task_id, event_sequence, recorded_at_micros \
             FROM a2a_push_pending_dispatches \
             WHERE recorded_at_micros <= $1 \
             LIMIT $2",
        )
        .bind(cutoff)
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
                        recorded_at: pg_micros_to_systime(recorded_at_micros),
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
        let since_micros = pg_systime_to_micros(since);
        let rows: Vec<(
            String,
            String,
            i64,
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            i32,
            Option<i32>,
            Option<String>,
        )> = sqlx::query_as(
            "SELECT task_id, config_id, event_sequence, claimed_at_micros, \
                    first_attempted_at_micros, last_attempted_at_micros, \
                    gave_up_at_micros, delivery_attempt_count, \
                    last_http_status, last_error_class \
             FROM a2a_push_deliveries \
             WHERE tenant = $1 AND status = 'GaveUp' AND gave_up_at_micros >= $2 \
             ORDER BY gave_up_at_micros DESC \
             LIMIT $3",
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
                first_attempted_at: pg_micros_to_systime(first.unwrap_or(claimed)),
                last_attempted_at: pg_micros_to_systime(last.unwrap_or(gave_up)),
                gave_up_at: pg_micros_to_systime(gave_up),
                delivery_attempt_count: count.max(0) as u32,
                last_http_status: http.map(|s| s as u16),
                last_error_class: err
                    .as_deref()
                    .and_then(pg_error_class_from_json)
                    .unwrap_or(DeliveryErrorClass::NetworkError),
            });
        }
        Ok(out)
    }
}

/// PostgreSQL parity tests require a running PostgreSQL instance.
///
/// Run tests:
///   DATABASE_URL=postgres://user:pass@localhost/a2a_test \
///     cargo test --features postgres -p turul-a2a --lib -- storage::postgres --test-threads=1
#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::parity_tests;

    async fn storage() -> PostgresA2aStorage {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://localhost/a2a_test".into());
        let storage = PostgresA2aStorage::new(PostgresConfig {
            database_url: url,
            max_connections: 5,
            ..Default::default()
        })
        .await
        .unwrap();

        // Clean tables for test isolation
        sqlx::query("DELETE FROM a2a_push_deliveries")
            .execute(&storage.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM a2a_task_events")
            .execute(&storage.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM a2a_push_configs")
            .execute(&storage.pool)
            .await
            .unwrap();
        let _ = sqlx::query("DELETE FROM a2a_task_artifacts")
            .execute(&storage.pool)
            .await;
        sqlx::query("DELETE FROM a2a_tasks")
            .execute(&storage.pool)
            .await
            .unwrap();

        storage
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

    /// Backend shape assertion: a status transition does
    /// not rewrite the separated artifact row, and the task blob carries
    /// no artifact bodies.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_status_transition_does_not_rewrite_artifact_row() {
        let s = storage().await;
        s.create_task(
            "default",
            "owner",
            Task::new("pg-shape-1", TaskStatus::new(TaskState::Submitted)).with_context_id("ctx"),
        )
        .await
        .unwrap();
        s.append_artifact(
            "default",
            "pg-shape-1",
            "owner",
            Artifact::new("art-1", vec![turul_a2a_types::Part::text("body")]),
            false,
            false,
        )
        .await
        .unwrap();

        let (blob, manifest): (serde_json::Value, serde_json::Value) = sqlx::query_as(
            "SELECT task_json, artifact_manifest FROM a2a_tasks WHERE task_id = 'pg-shape-1'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        let blob_task: turul_a2a_proto::Task = serde_json::from_value(blob).unwrap();
        assert!(blob_task.artifacts.is_empty());
        assert_eq!(manifest.as_array().map(Vec::len), Some(1));

        let (before,): (String,) = sqlx::query_as(
            "SELECT updated_at::text FROM a2a_task_artifacts WHERE task_id = 'pg-shape-1' AND artifact_id = 'art-1'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();

        s.update_task_status(
            "default",
            "pg-shape-1",
            "owner",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();

        let (after,): (String,) = sqlx::query_as(
            "SELECT updated_at::text FROM a2a_task_artifacts WHERE task_id = 'pg-shape-1' AND artifact_id = 'art-1'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(
            before, after,
            "status transition must not rewrite artifact row"
        );
    }

    /// The persisted `status_state` is the proto wire name owned by
    /// `TaskState::wire_name`, and `status_timestamp` is the sort key of
    /// the status timestamp recorded on the task.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_persisted_state_is_wire_name() {
        let s = storage().await;
        s.create_task(
            "default",
            "owner",
            Task::new("pg-wire-1", TaskStatus::new(TaskState::Submitted)).with_context_id("ctx"),
        )
        .await
        .unwrap();
        let read = |s: PostgresA2aStorage| async move {
            sqlx::query_as::<_, (String, String)>(
                "SELECT status_state, status_timestamp FROM a2a_tasks WHERE task_id = 'pg-wire-1'",
            )
            .fetch_one(&s.pool)
            .await
            .unwrap()
        };
        assert_eq!(read(s.clone()).await.0, "TASK_STATE_SUBMITTED");

        let working = s
            .update_task_status(
                "default",
                "pg-wire-1",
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

    /// A task row without an artifact manifest (a store this release did
    /// not write) is a storage error, never read as a task whose artifacts
    /// sit inline in `task_json`. The fresh schema cannot hold such a row,
    /// so the test shadows `a2a_tasks` with a session-local temporary
    /// table that has a nullable manifest column; the single-connection
    /// pool keeps every query on that session.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_task_row_without_manifest_is_storage_error() {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://localhost/a2a_test".into());
        let s = PostgresA2aStorage::new(PostgresConfig {
            database_url: url,
            max_connections: 1,
            assume_schema_initialized: true,
        })
        .await
        .unwrap();
        sqlx::query(
            "CREATE TEMP TABLE a2a_tasks (
                tenant TEXT NOT NULL DEFAULT '',
                task_id TEXT NOT NULL,
                owner TEXT NOT NULL,
                task_json JSONB NOT NULL,
                context_id TEXT NOT NULL DEFAULT '',
                status_state TEXT NOT NULL DEFAULT '',
                status_timestamp TEXT COLLATE \"C\" NOT NULL,
                cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
                latest_event_sequence BIGINT NOT NULL DEFAULT 0,
                artifact_manifest JSONB,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant, task_id)
            )",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        let mut task = Task::new("pg-no-manifest-1", TaskStatus::new(TaskState::Submitted))
            .with_context_id("ctx");
        task.push_text_artifact("art-inline", "Result", "inline body");
        sqlx::query(
            "INSERT INTO a2a_tasks (tenant, task_id, owner, task_json, context_id, status_state, status_timestamp) \
             VALUES ('default', 'pg-no-manifest-1', 'owner', $1, 'ctx', 'TASK_STATE_SUBMITTED', '')",
        )
        .bind(PostgresA2aStorage::task_to_json(&task).unwrap())
        .execute(&s.pool)
        .await
        .unwrap();

        assert!(
            s.get_task("default", "pg-no-manifest-1", "owner", None)
                .await
                .is_err(),
            "a manifest-less row must not read as a task"
        );
        assert!(
            s.update_task_status(
                "default",
                "pg-no-manifest-1",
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

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn a_config_registered_during_a_commit_is_stamped_after_it() {
        let s = storage().await;
        let task_id = format!("floor-{}", uuid::Uuid::now_v7());
        let task = Task::new(
            &task_id,
            turul_a2a_types::TaskStatus::new(turul_a2a_types::TaskState::Working),
        );
        A2aTaskStorage::create_task(&s, "t", "owner", task)
            .await
            .unwrap();

        // A commit that has advanced the task's sequence and not finished.
        let mut commit = s.pool.begin().await.unwrap();
        sqlx::query("UPDATE a2a_tasks SET latest_event_sequence = 5 WHERE task_id = $1")
            .bind(&task_id)
            .execute(&mut *commit)
            .await
            .unwrap();

        let config = turul_a2a_proto::TaskPushNotificationConfig {
            tenant: "t".into(),
            id: "cfg".into(),
            task_id: task_id.clone(),
            url: "https://example.invalid/floor".into(),
            token: String::new(),
            authentication: None,
        };
        let (created, ()) = tokio::join!(
            A2aPushNotificationStorage::create_config(&s, "t", config),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                commit.commit().await.unwrap();
            }
        );
        created.unwrap();

        let floor: i64 = sqlx::query_scalar(
            "SELECT registered_after_event_sequence FROM a2a_push_configs WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(floor, 5);
    }

    async fn storage_with_retention(
        retention: crate::storage::RetentionConfig,
    ) -> PostgresA2aStorage {
        storage().await.with_retention(retention)
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_survives_within_ttl() {
        let s = storage_with_retention(crate::storage::RetentionConfig::new(3600, 3600)).await;
        parity_tests::test_cleanup_survives_within_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_events_and_tasks_past_ttl() {
        let s = storage_with_retention(crate::storage::RetentionConfig::new(1, 1)).await;
        parity_tests::test_cleanup_reaps_events_and_tasks_past_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_terminal_task_past_ttl() {
        let s = storage_with_retention(crate::storage::RetentionConfig::new(1, 0)).await;
        parity_tests::test_cleanup_reaps_terminal_task_past_ttl(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_removes_the_push_configs_of_deleted_tasks() {
        let s = storage_with_retention(crate::storage::RetentionConfig::new(1, 1)).await;
        parity_tests::test_cleanup_removes_the_push_configs_of_deleted_tasks(&s, &s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_sequence_continues_after_a_retained_tasks_events_expire() {
        let s = storage_with_retention(crate::storage::RetentionConfig::new(0, 1)).await;
        parity_tests::test_sequence_continues_after_a_retained_tasks_events_expire(&s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_reaps_only_terminal_tasks() {
        let s = storage_with_retention(crate::storage::RetentionConfig::new(1, 1)).await;
        parity_tests::test_cleanup_reaps_only_terminal_tasks(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_batched_drains_beyond_batch_size() {
        let s =
            storage_with_retention(crate::storage::RetentionConfig::new(1, 1).with_batch_size(2))
                .await;
        parity_tests::test_cleanup_batched_drains_beyond_batch_size(&s, &s, &s).await;
    }

    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_cleanup_zero_ttl_keeps_everything() {
        let s = storage_with_retention(crate::storage::RetentionConfig::DISABLED).await;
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

    async fn opted_in_storage() -> PostgresA2aStorage {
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
    // is set, new() MUST NOT run any DDL. Isolation strategy: provision
    // a throwaway schema and pin the connection's search_path to it via
    // the libpq `options` URL parameter, so the `a2a_*` table names
    // resolve into an empty namespace and the first INSERT fails with
    // "relation does not exist" — proof that create_tables() did not
    // run.
    #[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
    async fn test_assume_schema_initialized_skips_ddl() {
        let base_url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://localhost/a2a_test".into());

        let schema = format!(
            "a2a_no_ddl_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&base_url)
            .await
            .unwrap();
        // Test-only DDL with a controlled schema name (locally generated
        // from SystemTime nanos above); no caller-supplied input reaches
        // this format.
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
            .execute(&admin)
            .await
            .unwrap();

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");

        let storage = PostgresA2aStorage::new(PostgresConfig {
            database_url: scoped_url,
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
                    msg.contains("does not exist")
                        || msg.contains("a2a_tasks")
                        || msg.contains("relation"),
                    "expected missing-relation error, got: {msg}"
                );
            }
            other => panic!("expected DatabaseError, got: {other:?}"),
        }

        // Test-only DDL; same controlled-schema-name rationale as above.
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA \"{schema}\" CASCADE"
        )))
        .execute(&admin)
        .await;
    }
}
