//! Shared parity test functions for A2A storage backends.
//!
//! Each test takes a `&dyn A2aTaskStorage` so the same assertions apply to InMemory,
//! SQLite, PostgreSQL, and DynamoDB backends. Backend-specific test modules call
//! these functions with their own storage instance.

use turul_a2a_types::{Artifact, Message, Part, Role, Task, TaskState, TaskStatus};

use super::atomic::A2aAtomicStore;
use super::event_store::A2aEventStore;
use super::filter::TaskFilter;
use super::traits::{A2aPushNotificationStorage, A2aTaskStorage};
use crate::streaming::StreamEvent;

fn make_task(task_id: &str, context_id: &str) -> Task {
    Task::new(task_id, TaskStatus::new(TaskState::Submitted)).with_context_id(context_id)
}

fn make_message(id: &str, text: &str) -> Message {
    Message::new(id, Role::User, vec![Part::text(text)])
}

fn make_artifact(id: &str, text: &str) -> Artifact {
    Artifact::new(id, vec![Part::text(text)])
}

// =========================================================
// P2-001: CRUD round-trip
// =========================================================
pub async fn test_create_and_retrieve(storage: &dyn A2aTaskStorage) {
    let task = make_task("parity-crud-1", "ctx-1");
    let created = storage
        .create_task("default", "owner-a", task)
        .await
        .unwrap();
    assert_eq!(created.id(), "parity-crud-1");
    assert_eq!(created.context_id(), "ctx-1");

    // Get
    let fetched = storage
        .get_task("default", "parity-crud-1", "owner-a", None)
        .await
        .unwrap();
    assert!(fetched.is_some());
    let fetched = fetched.unwrap();
    assert_eq!(fetched.id(), "parity-crud-1");

    // Get nonexistent
    let missing = storage
        .get_task("default", "nonexistent", "owner-a", None)
        .await
        .unwrap();
    assert!(missing.is_none());

    // Delete
    assert!(
        storage
            .delete_task("default", "parity-crud-1", "owner-a")
            .await
            .unwrap()
    );
    // Second delete returns false
    assert!(
        !storage
            .delete_task("default", "parity-crud-1", "owner-a")
            .await
            .unwrap()
    );
}

// =========================================================
// P2-004: State machine enforcement
// =========================================================
pub async fn test_state_machine_enforcement(storage: &dyn A2aTaskStorage) {
    let task = make_task("sm-1", "ctx-sm");
    storage
        .create_task("default", "owner-a", task)
        .await
        .unwrap();

    // Valid: Submitted -> Working
    let updated = storage
        .update_task_status(
            "default",
            "sm-1",
            "owner-a",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();
    assert_eq!(
        updated.status().unwrap().state().unwrap(),
        TaskState::Working
    );

    // Valid: Working -> InputRequired
    storage
        .update_task_status(
            "default",
            "sm-1",
            "owner-a",
            TaskStatus::new(TaskState::InputRequired),
        )
        .await
        .unwrap();

    // Valid: InputRequired -> Working
    storage
        .update_task_status(
            "default",
            "sm-1",
            "owner-a",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();

    // Valid: Working -> Completed
    storage
        .update_task_status(
            "default",
            "sm-1",
            "owner-a",
            TaskStatus::new(TaskState::Completed),
        )
        .await
        .unwrap();
}

// =========================================================
// P2-004: Terminal state rejection
// =========================================================
pub async fn test_terminal_state_rejection(storage: &dyn A2aTaskStorage) {
    for (i, terminal) in [
        TaskState::Completed,
        TaskState::Failed,
        TaskState::Canceled,
        TaskState::Rejected,
    ]
    .iter()
    .enumerate()
    {
        let id = format!("term-{i}");
        let task = make_task(&id, "ctx-term");
        storage
            .create_task("default", "owner-a", task)
            .await
            .unwrap();

        // Move to Working first (Submitted -> Working is valid)
        storage
            .update_task_status(
                "default",
                &id,
                "owner-a",
                TaskStatus::new(TaskState::Working),
            )
            .await
            .unwrap();

        // Move to terminal (Working -> terminal is valid for all except Rejected)
        if *terminal == TaskState::Rejected {
            // Rejected is only valid from Submitted, so create a new task
            let id2 = format!("term-rej-{i}");
            storage
                .create_task("default", "owner-a", make_task(&id2, "ctx-term"))
                .await
                .unwrap();
            storage
                .update_task_status(
                    "default",
                    &id2,
                    "owner-a",
                    TaskStatus::new(TaskState::Rejected),
                )
                .await
                .unwrap();
            // Now try to transition away from Rejected
            let result = storage
                .update_task_status(
                    "default",
                    &id2,
                    "owner-a",
                    TaskStatus::new(TaskState::Working),
                )
                .await;
            assert!(
                result.is_err(),
                "Terminal {terminal:?} should reject transitions"
            );
        } else {
            storage
                .update_task_status("default", &id, "owner-a", TaskStatus::new(*terminal))
                .await
                .unwrap();
            // Try to transition away
            let result = storage
                .update_task_status(
                    "default",
                    &id,
                    "owner-a",
                    TaskStatus::new(TaskState::Working),
                )
                .await;
            assert!(
                result.is_err(),
                "Terminal {terminal:?} should reject transitions"
            );
        }
    }
}

// =========================================================
// P2-014: Tenant isolation
// =========================================================
pub async fn test_tenant_isolation(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("tenant-a", "owner", make_task("ti-1", "ctx"))
        .await
        .unwrap();
    storage
        .create_task("tenant-b", "owner", make_task("ti-2", "ctx"))
        .await
        .unwrap();

    // Tenant A can't see Tenant B's task
    let result = storage
        .get_task("tenant-a", "ti-2", "owner", None)
        .await
        .unwrap();
    assert!(result.is_none(), "Tenant A should not see Tenant B's task");

    // Tenant B can't see Tenant A's task
    let result = storage
        .get_task("tenant-b", "ti-1", "owner", None)
        .await
        .unwrap();
    assert!(result.is_none(), "Tenant B should not see Tenant A's task");

    // List scoped by tenant
    let page_a = storage
        .list_tasks(TaskFilter {
            tenant: Some("tenant-a".to_string()),
            owner: Some("owner".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page_a.total_size, 1);
    assert_eq!(page_a.tasks[0].id(), "ti-1");

    // Tenant A can't delete Tenant B's task
    assert!(
        !storage
            .delete_task("tenant-a", "ti-2", "owner")
            .await
            .unwrap()
    );
}

// =========================================================
// P2-005: Owner isolation
// =========================================================
pub async fn test_owner_isolation(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "alice", make_task("oi-1", "ctx"))
        .await
        .unwrap();
    storage
        .create_task("default", "bob", make_task("oi-2", "ctx"))
        .await
        .unwrap();

    // Alice can't see Bob's task
    let result = storage
        .get_task("default", "oi-2", "alice", None)
        .await
        .unwrap();
    assert!(result.is_none());

    // Alice can't delete Bob's task
    assert!(
        !storage
            .delete_task("default", "oi-2", "alice")
            .await
            .unwrap()
    );

    // Alice can't update status on Bob's task
    let result = storage
        .update_task_status(
            "default",
            "oi-2",
            "alice",
            TaskStatus::new(TaskState::Working),
        )
        .await;
    assert!(result.is_err());
}

// =========================================================
// P2-005: History length semantics
// =========================================================
pub async fn test_history_length(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner", make_task("hl-1", "ctx"))
        .await
        .unwrap();

    // Append 5 messages
    for i in 0..5 {
        storage
            .append_message(
                "default",
                "hl-1",
                "owner",
                make_message(&format!("m-{i}"), &format!("msg {i}")),
            )
            .await
            .unwrap();
    }

    // history_length=0 -> empty history
    let task = storage
        .get_task("default", "hl-1", "owner", Some(0))
        .await
        .unwrap()
        .unwrap();
    assert!(
        task.history().is_empty(),
        "history_length=0 should return empty history"
    );

    // history_length=None -> all messages
    let task = storage
        .get_task("default", "hl-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        task.history().len(),
        5,
        "history_length=None should return all"
    );

    // history_length=2 -> last 2
    let task = storage
        .get_task("default", "hl-1", "owner", Some(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.history().len(), 2, "history_length=2 should return 2");
    // Should be the LAST 2 messages
    assert_eq!(task.history()[0].message_id, "m-3");
    assert_eq!(task.history()[1].message_id, "m-4");

    // history_length larger than the history -> all of it, in order
    // (A2A v1.0.1 §3.2.4: "at most this many recent messages").
    let task = storage
        .get_task("default", "hl-1", "owner", Some(10))
        .await
        .unwrap()
        .unwrap();
    let ids: Vec<&str> = task
        .history()
        .iter()
        .map(|m| m.message_id.as_str())
        .collect();
    assert_eq!(ids, ["m-0", "m-1", "m-2", "m-3", "m-4"]);

    // ListTasks applies the same semantics per task (A2A v1.0.1 §3.1.4 input
    // historyLength, §3.2.4).
    let list_history = |history_length: Option<i32>| TaskFilter {
        tenant: Some("default".to_string()),
        owner: Some("owner".to_string()),
        history_length,
        ..Default::default()
    };
    for (history_length, expected) in [
        (None, vec!["m-0", "m-1", "m-2", "m-3", "m-4"]),
        (Some(0), vec![]),
        (Some(2), vec!["m-3", "m-4"]),
        (Some(10), vec!["m-0", "m-1", "m-2", "m-3", "m-4"]),
    ] {
        let page = storage
            .list_tasks(list_history(history_length))
            .await
            .unwrap();
        assert_eq!(page.tasks.len(), 1);
        let ids: Vec<&str> = page.tasks[0]
            .history()
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids, expected, "ListTasks historyLength={history_length:?}");
    }
}

/// Walk every page of a listing; returns the task ids page by page and
/// asserts the invariants every page must hold.
async fn collect_task_pages(
    storage: &dyn A2aTaskStorage,
    filter: TaskFilter,
    expected_total: i32,
) -> Vec<Vec<String>> {
    let page_size = filter
        .page_size
        .expect("collect_task_pages needs a page size");
    let mut pages = Vec::new();
    let mut page_token = None;
    loop {
        let page = storage
            .list_tasks(TaskFilter {
                page_token: page_token.clone(),
                ..filter.clone()
            })
            .await
            .unwrap();
        assert_eq!(page.total_size, expected_total, "total_size on every page");
        assert_eq!(page.page_size, page_size, "page_size echoes the request");
        assert!(page.tasks.len() as i32 <= page_size);
        pages.push(page.tasks.iter().map(|t| t.id().to_string()).collect());
        if page.next_page_token.is_empty() {
            break;
        }
        assert_eq!(
            page.tasks.len() as i32,
            page_size,
            "only the final page may be short"
        );
        page_token = Some(page.next_page_token);
        assert!(pages.len() <= 10, "pagination does not terminate");
    }
    pages
}

fn pages_of(ids: &[&str], page_size: usize) -> Vec<Vec<String>> {
    ids.chunks(page_size)
        .map(|c| c.iter().map(|s| s.to_string()).collect())
        .collect()
}

// =========================================================
// P2-009: List pagination
// =========================================================
pub async fn test_list_pagination(storage: &dyn A2aTaskStorage) {
    // pg-6 has the latest status timestamp.
    for i in 0..7 {
        storage
            .create_task(
                "default",
                "owner",
                make_task_at(&format!("pg-{i}"), "ctx-pg", i),
            )
            .await
            .unwrap();
    }

    let pages = collect_task_pages(
        storage,
        TaskFilter {
            tenant: Some("default".to_string()),
            owner: Some("owner".to_string()),
            context_id: Some("ctx-pg".to_string()),
            page_size: Some(3),
            ..Default::default()
        },
        7,
    )
    .await;
    assert_eq!(
        pages,
        pages_of(&["pg-6", "pg-5", "pg-4", "pg-3", "pg-2", "pg-1", "pg-0"], 3),
        "status timestamp DESC across pages, nothing skipped or repeated"
    );
}

/// A2A v1.0.1 §3.1.4: the final page MUST carry an empty
/// `nextPageToken`, including when the total is an exact multiple of the
/// page size.
pub async fn test_list_pagination_exact_multiple(storage: &dyn A2aTaskStorage) {
    for i in 0..6 {
        storage
            .create_task(
                "default",
                "owner",
                make_task_at(&format!("em-{i}"), "ctx-em", i),
            )
            .await
            .unwrap();
    }
    let pages = collect_task_pages(
        storage,
        TaskFilter {
            tenant: Some("default".to_string()),
            owner: Some("owner".to_string()),
            context_id: Some("ctx-em".to_string()),
            page_size: Some(3),
            ..Default::default()
        },
        6,
    )
    .await;
    assert_eq!(
        pages,
        pages_of(&["em-5", "em-4", "em-3", "em-2", "em-1", "em-0"], 3),
        "two full pages; the second is final and has an empty token"
    );
}

/// `ListTasksRequest.page_size`: unset means 50; 1 and 100 are the
/// bounds; anything outside them is rejected rather than clamped.
pub async fn test_list_page_size_bounds(storage: &dyn A2aTaskStorage) {
    for i in 0..2 {
        storage
            .create_task(
                "default",
                "owner-ps",
                make_task(&format!("ps-{i}"), "ctx-ps"),
            )
            .await
            .unwrap();
    }
    let filter = |page_size: Option<i32>| TaskFilter {
        tenant: Some("default".to_string()),
        owner: Some("owner-ps".to_string()),
        page_size,
        ..Default::default()
    };

    let page = storage.list_tasks(filter(None)).await.unwrap();
    assert_eq!(page.page_size, 50);
    assert_eq!(page.tasks.len(), 2);

    let page = storage.list_tasks(filter(Some(1))).await.unwrap();
    assert_eq!(page.page_size, 1);
    assert_eq!(page.tasks.len(), 1);
    assert!(!page.next_page_token.is_empty());

    let page = storage.list_tasks(filter(Some(100))).await.unwrap();
    assert_eq!(page.page_size, 100);
    assert_eq!(page.tasks.len(), 2);
    assert!(page.next_page_token.is_empty());

    for bad in [0, -1, 101] {
        match storage.list_tasks(filter(Some(bad))).await {
            Err(super::A2aStorageError::InvalidListRequest(msg)) => {
                assert!(msg.contains("pageSize"), "{msg}")
            }
            other => panic!("pageSize={bad} must be rejected, got {other:?}"),
        }
    }

    match storage
        .list_tasks(TaskFilter {
            page_token: Some("not-a-cursor".into()),
            ..filter(None)
        })
        .await
    {
        Err(super::A2aStorageError::InvalidListRequest(_)) => {}
        other => panic!("a foreign pageToken must be rejected, got {other:?}"),
    }
}

// =========================================================
// P2-011: List filter by status
// =========================================================
pub async fn test_list_filter_by_status(storage: &dyn A2aTaskStorage) {
    for i in 0..3 {
        storage
            .create_task("default", "owner", make_task(&format!("fs-{i}"), "ctx-fs"))
            .await
            .unwrap();
    }
    // Move task 0 and 2 to Working
    storage
        .update_task_status(
            "default",
            "fs-0",
            "owner",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();
    storage
        .update_task_status(
            "default",
            "fs-2",
            "owner",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();

    let page = storage
        .list_tasks(TaskFilter {
            tenant: Some("default".to_string()),
            owner: Some("owner".to_string()),
            status: Some(TaskState::Working),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.total_size, 2);
    let ids: Vec<&str> = page.tasks.iter().map(|t| t.id()).collect();
    assert_eq!(
        ids,
        ["fs-2", "fs-0"],
        "only Working tasks, latest status first"
    );
    for task in &page.tasks {
        assert_eq!(task.status().unwrap().state().unwrap(), TaskState::Working);
    }

    let page = storage
        .list_tasks(TaskFilter {
            tenant: Some("default".to_string()),
            owner: Some("owner".to_string()),
            status: Some(TaskState::Submitted),
            ..Default::default()
        })
        .await
        .unwrap();
    let ids: Vec<&str> = page.tasks.iter().map(|t| t.id()).collect();
    assert_eq!(ids, ["fs-1"]);
    assert_eq!(page.total_size, 1);
}

// =========================================================
// P2-008: List filter by context_id
// =========================================================
pub async fn test_list_filter_by_context_id(storage: &dyn A2aTaskStorage) {
    for (offset, (id, ctx)) in [
        ("fc-1", "ctx-alpha"),
        ("fc-2", "ctx-beta"),
        ("fc-3", "ctx-alpha"),
    ]
    .into_iter()
    .enumerate()
    {
        storage
            .create_task("default", "owner", make_task_at(id, ctx, offset as i64))
            .await
            .unwrap();
    }

    let page = storage
        .list_tasks(TaskFilter {
            tenant: Some("default".to_string()),
            owner: Some("owner".to_string()),
            context_id: Some("ctx-alpha".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.total_size, 2);
    let ids: Vec<&str> = page.tasks.iter().map(|t| t.id()).collect();
    assert_eq!(ids, ["fc-3", "fc-1"], "only ctx-alpha tasks, latest first");
}

// =========================================================
// P2-006: Append message
// =========================================================
pub async fn test_append_message(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner", make_task("am-1", "ctx"))
        .await
        .unwrap();

    storage
        .append_message("default", "am-1", "owner", make_message("m-1", "first"))
        .await
        .unwrap();
    storage
        .append_message("default", "am-1", "owner", make_message("m-2", "second"))
        .await
        .unwrap();

    let task = storage
        .get_task("default", "am-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.history().len(), 2);
    assert_eq!(task.history()[0].message_id, "m-1");
    assert_eq!(task.history()[1].message_id, "m-2");
}

// =========================================================
// P2-007: Append artifact
// =========================================================
pub async fn test_append_artifact(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner", make_task("aa-1", "ctx"))
        .await
        .unwrap();

    storage
        .append_artifact(
            "default",
            "aa-1",
            "owner",
            make_artifact("art-1", "chunk1"),
            false,
            false,
        )
        .await
        .unwrap();

    let task = storage
        .get_task("default", "aa-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.artifacts().len(), 1);
    assert_eq!(task.artifacts()[0].artifact_id, "art-1");
}

// =========================================================
// Owner isolation for mutation APIs
// =========================================================
pub async fn test_owner_isolation_mutations(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "alice", make_task("oim-1", "ctx"))
        .await
        .unwrap();

    // Bob can't append message to Alice's task
    let result = storage
        .append_message("default", "oim-1", "bob", make_message("m-bad", "nope"))
        .await;
    assert!(
        result.is_err(),
        "Bob should not append message to Alice's task"
    );

    // Bob can't append artifact to Alice's task
    let result = storage
        .append_artifact(
            "default",
            "oim-1",
            "bob",
            make_artifact("a-bad", "nope"),
            false,
            false,
        )
        .await;
    assert!(
        result.is_err(),
        "Bob should not append artifact to Alice's task"
    );

    // Alice CAN append
    storage
        .append_message("default", "oim-1", "alice", make_message("m-ok", "yes"))
        .await
        .unwrap();
    storage
        .append_artifact(
            "default",
            "oim-1",
            "alice",
            make_artifact("a-ok", "yes"),
            false,
            false,
        )
        .await
        .unwrap();
}

// =========================================================
// P2-008: Artifact chunk semantics (append + last_chunk)
// =========================================================
pub async fn test_artifact_chunk_semantics(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner", make_task("acs-1", "ctx"))
        .await
        .unwrap();

    // First chunk: append=false (new artifact)
    storage
        .append_artifact(
            "default",
            "acs-1",
            "owner",
            make_artifact("art-1", "chunk-1"),
            false,
            false,
        )
        .await
        .unwrap();

    let task = storage
        .get_task("default", "acs-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.artifacts().len(), 1);
    assert_eq!(task.artifacts()[0].parts.len(), 1);

    // Second chunk: append=true, same artifact_id -> should append parts
    storage
        .append_artifact(
            "default",
            "acs-1",
            "owner",
            make_artifact("art-1", "chunk-2"),
            true,
            false,
        )
        .await
        .unwrap();

    let task = storage
        .get_task("default", "acs-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.artifacts().len(), 1, "should still be 1 artifact");
    assert_eq!(
        task.artifacts()[0].parts.len(),
        2,
        "should have 2 parts after append"
    );

    // Third chunk: append=true, last_chunk=true -> append parts, mark complete
    storage
        .append_artifact(
            "default",
            "acs-1",
            "owner",
            make_artifact("art-1", "chunk-3"),
            true,
            true,
        )
        .await
        .unwrap();

    let task = storage
        .get_task("default", "acs-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        task.artifacts()[0].parts.len(),
        3,
        "should have 3 parts total"
    );

    // New artifact with different ID: append=false
    storage
        .append_artifact(
            "default",
            "acs-1",
            "owner",
            make_artifact("art-2", "separate"),
            false,
            true,
        )
        .await
        .unwrap();

    let task = storage
        .get_task("default", "acs-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        task.artifacts().len(),
        2,
        "should have 2 distinct artifacts"
    );
}

// =========================================================
// P2-014: Task count
// =========================================================
pub async fn test_task_count(storage: &dyn A2aTaskStorage) {
    let initial = storage.task_count().await.unwrap();
    storage
        .create_task("default", "owner", make_task("tc-1", "ctx"))
        .await
        .unwrap();
    storage
        .create_task("default", "owner", make_task("tc-2", "ctx"))
        .await
        .unwrap();
    assert_eq!(storage.task_count().await.unwrap(), initial + 2);

    storage
        .delete_task("default", "tc-1", "owner")
        .await
        .unwrap();
    assert_eq!(storage.task_count().await.unwrap(), initial + 1);
}

// =========================================================
// P2-016: Push notification config CRUD
// =========================================================
pub async fn test_push_config_crud(storage: &dyn A2aPushNotificationStorage) {
    let config = turul_a2a_proto::TaskPushNotificationConfig {
        tenant: String::new(),
        id: String::new(), // server generates
        task_id: "task-1".to_string(),
        url: "https://example.com/webhook".to_string(),
        token: "tok-123".to_string(),
        authentication: None,
    };

    let created = storage.create_config("default", config).await.unwrap();
    assert!(!created.id.is_empty(), "server should generate config id");
    assert_eq!(created.task_id, "task-1");

    // Get
    let fetched = storage
        .get_config("default", "task-1", &created.id)
        .await
        .unwrap();
    assert!(fetched.is_some());

    // Get nonexistent
    let missing = storage
        .get_config("default", "task-1", "nope")
        .await
        .unwrap();
    assert!(missing.is_none());
}

// =========================================================
// P2-017: Push config idempotent delete
// =========================================================
pub async fn test_push_config_idempotent_delete(storage: &dyn A2aPushNotificationStorage) {
    let config = turul_a2a_proto::TaskPushNotificationConfig {
        tenant: String::new(),
        id: String::new(),
        task_id: "task-del".to_string(),
        url: "https://example.com/hook".to_string(),
        token: String::new(),
        authentication: None,
    };

    let created = storage.create_config("default", config).await.unwrap();

    // Delete succeeds
    storage
        .delete_config("default", "task-del", &created.id)
        .await
        .unwrap();
    // Second delete also succeeds (idempotent)
    storage
        .delete_config("default", "task-del", &created.id)
        .await
        .unwrap();
    // Get returns None
    assert!(
        storage
            .get_config("default", "task-del", &created.id)
            .await
            .unwrap()
            .is_none()
    );
}

// =========================================================
// P2-017: Push config list pagination
// =========================================================
pub async fn test_push_config_list_pagination(storage: &dyn A2aPushNotificationStorage) {
    // Create 5 configs for one task
    for i in 0..5 {
        let config = turul_a2a_proto::TaskPushNotificationConfig {
            tenant: String::new(),
            id: String::new(),
            task_id: "task-pg".to_string(),
            url: format!("https://example.com/hook-{i}"),
            token: String::new(),
            authentication: None,
        };
        storage.create_config("default", config).await.unwrap();
    }

    // Page through with page_size=2
    let mut all_ids = Vec::new();
    let mut page_token = None;

    loop {
        let page = storage
            .list_configs("default", "task-pg", page_token.as_deref(), Some(2))
            .await
            .unwrap();
        assert!(page.configs.len() <= 2);
        all_ids.extend(page.configs.iter().map(|c| c.id.clone()));

        if page.next_page_token.is_empty() {
            break;
        }
        page_token = Some(page.next_page_token);
    }

    assert_eq!(
        all_ids.len(),
        5,
        "should collect all 5 configs across pages"
    );
    let unique: std::collections::HashSet<_> = all_ids.iter().collect();
    assert_eq!(unique.len(), 5, "no duplicate configs");
}

/// The final push-config page carries an empty `nextPageToken` even when
/// the total is an exact multiple of the page size.
pub async fn test_push_config_list_pagination_exact_multiple(
    storage: &dyn A2aPushNotificationStorage,
) {
    let mut created = std::collections::HashSet::new();
    for i in 0..4 {
        let config = turul_a2a_proto::TaskPushNotificationConfig {
            tenant: String::new(),
            id: String::new(),
            task_id: "task-em".to_string(),
            url: format!("https://example.com/hook-{i}"),
            token: String::new(),
            authentication: None,
        };
        created.insert(storage.create_config("default", config).await.unwrap().id);
    }

    let mut pages: Vec<Vec<String>> = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let page = storage
            .list_configs("default", "task-em", page_token.as_deref(), Some(2))
            .await
            .unwrap();
        pages.push(page.configs.iter().map(|c| c.id.clone()).collect());
        if page.next_page_token.is_empty() {
            break;
        }
        page_token = Some(page.next_page_token);
        assert!(pages.len() <= 5, "pagination does not terminate");
    }

    assert_eq!(
        pages.iter().map(Vec::len).collect::<Vec<_>>(),
        [2, 2],
        "two full pages and no trailing empty page"
    );
    let listed: std::collections::HashSet<String> = pages.into_iter().flatten().collect();
    assert_eq!(listed, created);
}

// =========================================================
// P2-018: Push config tenant isolation
// =========================================================
pub async fn test_push_config_tenant_isolation(storage: &dyn A2aPushNotificationStorage) {
    let config = turul_a2a_proto::TaskPushNotificationConfig {
        tenant: String::new(),
        id: String::new(),
        task_id: "task-iso".to_string(),
        url: "https://example.com/hook".to_string(),
        token: String::new(),
        authentication: None,
    };

    let created = storage.create_config("tenant-a", config).await.unwrap();

    // Tenant B can't see Tenant A's config
    let result = storage
        .get_config("tenant-b", "task-iso", &created.id)
        .await
        .unwrap();
    assert!(result.is_none());
}

// =========================================================
// Event store parity tests
// =========================================================

fn make_status_event(state: &str) -> StreamEvent {
    StreamEvent::StatusUpdate {
        status_update: crate::streaming::StatusUpdatePayload {
            task_id: String::new(),
            context_id: String::new(),
            status: serde_json::json!({"state": state}),
        },
    }
}

pub async fn test_event_append_and_retrieve(storage: &dyn A2aEventStore) {
    let seq1 = storage
        .append_event("default", "evt-1", make_status_event("WORKING"))
        .await
        .unwrap();
    assert_eq!(seq1, 1);

    let seq2 = storage
        .append_event("default", "evt-1", make_status_event("COMPLETED"))
        .await
        .unwrap();
    assert_eq!(seq2, 2);

    // Get all events
    let events = storage
        .get_events_after("default", "evt-1", 0)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, 1);
    assert_eq!(events[1].0, 2);

    // Get events after seq 1
    let events = storage
        .get_events_after("default", "evt-1", 1)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 2);

    // Get events after seq 2 (none left)
    let events = storage
        .get_events_after("default", "evt-1", 2)
        .await
        .unwrap();
    assert!(events.is_empty());
}

pub async fn test_event_monotonic_ordering(storage: &dyn A2aEventStore) {
    for i in 1..=5 {
        let seq = storage
            .append_event("default", "ord-1", make_status_event(&format!("state-{i}")))
            .await
            .unwrap();
        assert_eq!(seq, i as u64);
    }

    let events = storage
        .get_events_after("default", "ord-1", 0)
        .await
        .unwrap();
    // Must be in order
    for (i, (seq, _)) in events.iter().enumerate() {
        assert_eq!(*seq, (i + 1) as u64);
    }
}

pub async fn test_event_per_task_isolation(storage: &dyn A2aEventStore) {
    // Events for task A
    storage
        .append_event("default", "iso-a", make_status_event("A1"))
        .await
        .unwrap();
    storage
        .append_event("default", "iso-a", make_status_event("A2"))
        .await
        .unwrap();

    // Events for task B
    storage
        .append_event("default", "iso-b", make_status_event("B1"))
        .await
        .unwrap();

    // Task A has 2 events
    let a_events = storage
        .get_events_after("default", "iso-a", 0)
        .await
        .unwrap();
    assert_eq!(a_events.len(), 2);

    // Task B has 1 event
    let b_events = storage
        .get_events_after("default", "iso-b", 0)
        .await
        .unwrap();
    assert_eq!(b_events.len(), 1);

    // Sequences are per-task
    assert_eq!(a_events[0].0, 1);
    assert_eq!(b_events[0].0, 1);
}

pub async fn test_event_tenant_isolation(storage: &dyn A2aEventStore) {
    storage
        .append_event("tenant-x", "iso-t", make_status_event("X"))
        .await
        .unwrap();
    storage
        .append_event("tenant-y", "iso-t", make_status_event("Y"))
        .await
        .unwrap();

    // Same task_id, different tenants — isolated
    let x_events = storage
        .get_events_after("tenant-x", "iso-t", 0)
        .await
        .unwrap();
    assert_eq!(x_events.len(), 1);

    let y_events = storage
        .get_events_after("tenant-y", "iso-t", 0)
        .await
        .unwrap();
    assert_eq!(y_events.len(), 1);
}

pub async fn test_event_latest_sequence(storage: &dyn A2aEventStore) {
    assert_eq!(
        storage.latest_sequence("default", "seq-t").await.unwrap(),
        0
    );

    storage
        .append_event("default", "seq-t", make_status_event("S1"))
        .await
        .unwrap();
    assert_eq!(
        storage.latest_sequence("default", "seq-t").await.unwrap(),
        1
    );

    storage
        .append_event("default", "seq-t", make_status_event("S2"))
        .await
        .unwrap();
    storage
        .append_event("default", "seq-t", make_status_event("S3"))
        .await
        .unwrap();
    assert_eq!(
        storage.latest_sequence("default", "seq-t").await.unwrap(),
        3
    );
}

pub async fn test_event_empty_task(storage: &dyn A2aEventStore) {
    let events = storage
        .get_events_after("default", "nonexistent", 0)
        .await
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(
        storage
            .latest_sequence("default", "nonexistent")
            .await
            .unwrap(),
        0
    );
}

// =========================================================
// Atomic store parity tests
// =========================================================

/// Helper to create a status event for atomic tests.
fn make_status_event_for(task_id: &str, context_id: &str, state: &str) -> StreamEvent {
    StreamEvent::StatusUpdate {
        status_update: crate::streaming::StatusUpdatePayload {
            task_id: task_id.to_string(),
            context_id: context_id.to_string(),
            status: serde_json::json!({"state": state}),
        },
    }
}

/// AT-001: create_task_with_events writes task and events atomically.
/// Both are readable after the call.
pub async fn test_atomic_create_task_with_events(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("at-create-1", "ctx-1");
    let evts = vec![make_status_event_for(
        "at-create-1",
        "ctx-1",
        "TASK_STATE_SUBMITTED",
    )];

    let (created, seqs) = atomic
        .create_task_with_events("default", "owner-1", task, evts)
        .await
        .unwrap();

    assert_eq!(created.id(), "at-create-1");
    assert_eq!(seqs.len(), 1);
    assert_eq!(seqs[0], 1);

    // Task is readable via task storage
    let fetched = tasks
        .get_task("default", "at-create-1", "owner-1", None)
        .await
        .unwrap()
        .expect("Task should exist after atomic create");
    assert_eq!(fetched.id(), "at-create-1");
    assert_eq!(status_time(&created), status_time(&fetched));

    // Events are readable via event store
    let stored_events = events
        .get_events_after("default", "at-create-1", 0)
        .await
        .unwrap();
    assert_eq!(stored_events.len(), 1);
    assert_eq!(stored_events[0].0, 1);
    assert_event_status_time_matches(&stored_events[0].1, &fetched);
}

/// The status-update event committed with a status write carries the
/// same timestamp the write recorded on the task.
fn assert_event_status_time_matches(event: &StreamEvent, task: &Task) {
    let StreamEvent::StatusUpdate { status_update } = event else {
        panic!("expected a status update, got {event:?}");
    };
    let task_ts = task.as_proto().status.as_ref().unwrap().timestamp.as_ref();
    assert_eq!(
        status_update.status["timestamp"],
        serde_json::to_value(task_ts.expect("status write records a timestamp")).unwrap()
    );
}

/// AT-002: update_task_status_with_events updates status and appends events atomically.
pub async fn test_atomic_update_status_with_events(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    // Setup: create task first
    let task = make_task("at-status-1", "ctx-1");
    tasks.create_task("default", "owner-1", task).await.unwrap();

    // Atomic status update with event
    let evts = vec![make_status_event_for(
        "at-status-1",
        "ctx-1",
        "TASK_STATE_WORKING",
    )];
    let (updated, seqs) = atomic
        .update_task_status_with_events(
            "default",
            "at-status-1",
            "owner-1",
            TaskStatus::new(TaskState::Working),
            evts,
        )
        .await
        .unwrap();

    assert_eq!(seqs.len(), 1);
    assert_eq!(
        updated.status().unwrap().state().unwrap(),
        TaskState::Working
    );

    // Verify via reads
    let fetched = tasks
        .get_task("default", "at-status-1", "owner-1", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.status().unwrap().state().unwrap(),
        TaskState::Working
    );
    assert_eq!(status_time(&updated), status_time(&fetched));

    let stored_events = events
        .get_events_after("default", "at-status-1", 0)
        .await
        .unwrap();
    assert_eq!(stored_events.len(), 1);
    assert_event_status_time_matches(&stored_events[0].1, &fetched);
}

/// AT-003: update_task_status_with_events rejects invalid transitions
/// and neither task nor events are modified.
pub async fn test_atomic_status_rejects_invalid_transition(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    // Setup: create a completed task
    let task = make_task("at-invalid-1", "ctx-1");
    tasks.create_task("default", "owner-1", task).await.unwrap();
    tasks
        .update_task_status(
            "default",
            "at-invalid-1",
            "owner-1",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();
    tasks
        .update_task_status(
            "default",
            "at-invalid-1",
            "owner-1",
            TaskStatus::new(TaskState::Completed),
        )
        .await
        .unwrap();

    // Attempt invalid transition (Completed → Working) with event
    let evts = vec![make_status_event_for(
        "at-invalid-1",
        "ctx-1",
        "TASK_STATE_WORKING",
    )];
    let result = atomic
        .update_task_status_with_events(
            "default",
            "at-invalid-1",
            "owner-1",
            TaskStatus::new(TaskState::Working),
            evts,
        )
        .await;

    assert!(result.is_err(), "Invalid transition should fail");

    // Verify task is still Completed (not modified)
    let fetched = tasks
        .get_task("default", "at-invalid-1", "owner-1", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.status().unwrap().state().unwrap(),
        TaskState::Completed
    );

    // Verify no events were written
    let stored_events = events
        .get_events_after("default", "at-invalid-1", 0)
        .await
        .unwrap();
    assert!(
        stored_events.is_empty(),
        "No events should be written on failed atomic op"
    );
}

/// AT-004: update_task_with_events replaces task and appends events atomically.
pub async fn test_atomic_update_task_with_events(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    // Setup: create task
    let task = make_task("at-update-1", "ctx-1");
    tasks.create_task("default", "owner-1", task).await.unwrap();

    // Mutate task (add artifact, change status) and append events
    let mut updated_task = tasks
        .get_task("default", "at-update-1", "owner-1", None)
        .await
        .unwrap()
        .unwrap();
    updated_task.set_status(TaskStatus::new(TaskState::Working));
    updated_task.push_text_artifact("art-1", "Result", "some output");
    updated_task.complete();

    let evts = vec![
        make_status_event_for("at-update-1", "ctx-1", "TASK_STATE_WORKING"),
        make_status_event_for("at-update-1", "ctx-1", "TASK_STATE_COMPLETED"),
    ];
    let seqs = atomic
        .update_task_with_events("default", "owner-1", updated_task, evts)
        .await
        .unwrap();

    assert_eq!(seqs.len(), 2);
    assert_eq!(seqs[0], 1);
    assert_eq!(seqs[1], 2);

    // Verify task has updated state
    let fetched = tasks
        .get_task("default", "at-update-1", "owner-1", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.status().unwrap().state().unwrap(),
        TaskState::Completed
    );
    assert!(!fetched.artifacts().is_empty());

    // Verify events
    let stored_events = events
        .get_events_after("default", "at-update-1", 0)
        .await
        .unwrap();
    assert_eq!(stored_events.len(), 2);
}

/// A single `update_task_with_events` call that introduces a new,
/// non-trivial artifact while driving the task straight to a terminal
/// state, with the matching working+completed events in the same call.
/// This is the artifact-separation exercise of the atomic terminal-CAS
/// write path: the new artifact must be reconciled into a durable record
/// inside the same transaction as the terminal status, and read back
/// byte-identically afterwards.
pub async fn test_atomic_terminal_with_new_artifact_in_one_call(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    tasks
        .create_task("default", "owner-1", make_task("at-term-art-1", "ctx-1"))
        .await
        .unwrap();

    let body = "y".repeat(48 * 1024);
    let mut updated = tasks
        .get_task("default", "at-term-art-1", "owner-1", None)
        .await
        .unwrap()
        .unwrap();
    updated.set_status(TaskStatus::new(TaskState::Working));
    updated.push_text_artifact("art-final", "Result", &body);
    updated.complete();

    let evts = vec![
        make_status_event_for("at-term-art-1", "ctx-1", "TASK_STATE_WORKING"),
        make_status_event_for("at-term-art-1", "ctx-1", "TASK_STATE_COMPLETED"),
    ];
    let seqs = atomic
        .update_task_with_events("default", "owner-1", updated, evts)
        .await
        .unwrap();
    assert_eq!(seqs.len(), 2);

    let fetched = tasks
        .get_task("default", "at-term-art-1", "owner-1", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fetched.status().unwrap().state().unwrap(),
        TaskState::Completed
    );
    assert_eq!(fetched.artifacts().len(), 1);
    assert_eq!(fetched.artifacts()[0].artifact_id, "art-final");
    assert_eq!(artifact_text(&fetched.artifacts()[0], 0), body);

    let stored_events = events
        .get_events_after("default", "at-term-art-1", 0)
        .await
        .unwrap();
    assert_eq!(stored_events.len(), 2);

    // A second terminal write must be rejected — the artifact reconcile
    // does not weaken the single-terminal-writer guarantee.
    let mut again = fetched;
    again.push_text_artifact("art-late", "Result", "too late");
    let reattempt = atomic
        .update_task_with_events(
            "default",
            "owner-1",
            again,
            vec![make_status_event_for(
                "at-term-art-1",
                "ctx-1",
                "TASK_STATE_COMPLETED",
            )],
        )
        .await;
    assert!(
        reattempt.is_err(),
        "a second terminal write must be rejected even when it carries a new artifact"
    );
}

/// RYW-001: Read-your-writes across `A2aAtomicStore` and `A2aTaskStorage`.
///
/// Walks the exact sequence the send-message handler uses — the path
/// most sensitive to read-after-write races on distributed stores:
///
/// 1. `create_task_with_events` (Submitted) — atomic write.
/// 2. `get_task` immediately after — MUST see the task.
/// 3. `update_task_status_with_events` (Submitted → Working) — the
///    implementation re-reads the task internally to validate the
///    transition. If the backend serves a stale read here, this call
///    returns `TaskNotFound`, which the router surfaces as a spurious
///    404 even though the row exists in the backend.
/// 4. `get_task` again — MUST reflect Working state.
///
/// Backends that satisfy the contract:
/// - In-memory, SQLite, PostgreSQL: trivially (single lock / same
///   session).
/// - DynamoDB: requires `ConsistentRead=true` on task-table `GetItem`
///   and the CAS sequence helpers (see `storage::dynamodb`).
///
/// A backend that fails this test under real replication conditions
/// is non-compliant with the `A2aTaskStorage` read-your-writes clause.
pub async fn test_read_your_writes_across_traits(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
) {
    let task = make_task("ryw-1", "ctx-ryw");
    let submitted_evt = make_status_event_for("ryw-1", "ctx-ryw", "TASK_STATE_SUBMITTED");

    // Step 1: atomic create.
    atomic
        .create_task_with_events("default", "owner-ryw", task, vec![submitted_evt])
        .await
        .expect("atomic create_task_with_events should succeed");

    // Step 2: immediate read-back via the sibling trait must see the write.
    let fetched = tasks
        .get_task("default", "ryw-1", "owner-ryw", None)
        .await
        .expect("get_task must not error on a just-created task")
        .expect(
            "read-your-writes: get_task on the same instance must see the row written by \
             create_task_with_events — a None here indicates the backend violates the \
             A2aTaskStorage read-your-writes clause (see trait docs)",
        );
    assert_eq!(fetched.id(), "ryw-1");
    assert_eq!(
        fetched.status().unwrap().state().unwrap(),
        TaskState::Submitted
    );

    // Step 3: atomic status update — implementation internally re-reads
    // the task to validate the state-machine transition. A stale read
    // here would surface as `TaskNotFound` and fail this call.
    let working_evt = make_status_event_for("ryw-1", "ctx-ryw", "TASK_STATE_WORKING");
    atomic
        .update_task_status_with_events(
            "default",
            "ryw-1",
            "owner-ryw",
            TaskStatus::new(TaskState::Working),
            vec![working_evt],
        )
        .await
        .expect(
            "read-your-writes: update_task_status_with_events must observe the task just \
             written by create_task_with_events — a TaskNotFound here indicates the backend's \
             internal re-read serves stale data",
        );

    // Step 4: read-back after the second atomic write must reflect Working.
    let after = tasks
        .get_task("default", "ryw-1", "owner-ryw", None)
        .await
        .unwrap()
        .expect("task must still be present after status update");
    assert_eq!(
        after.status().unwrap().state().unwrap(),
        TaskState::Working,
        "read-your-writes: second get_task must reflect the Working state written by \
         update_task_status_with_events"
    );
}

/// AT-005: Atomic operations enforce owner isolation.
pub async fn test_atomic_owner_isolation(atomic: &dyn A2aAtomicStore, tasks: &dyn A2aTaskStorage) {
    // Create task owned by "alice"
    let task = make_task("at-owner-1", "ctx-1");
    tasks.create_task("default", "alice", task).await.unwrap();

    // "bob" cannot update status with events
    let evts = vec![make_status_event_for(
        "at-owner-1",
        "ctx-1",
        "TASK_STATE_WORKING",
    )];
    let result = atomic
        .update_task_status_with_events(
            "default",
            "at-owner-1",
            "bob",
            TaskStatus::new(TaskState::Working),
            evts,
        )
        .await;
    assert!(result.is_err(), "Wrong owner should fail");

    // "bob" cannot full-update with events
    let mut fake_task = make_task("at-owner-1", "ctx-1");
    fake_task.set_status(TaskStatus::new(TaskState::Working));
    let evts = vec![make_status_event_for(
        "at-owner-1",
        "ctx-1",
        "TASK_STATE_WORKING",
    )];
    let result = atomic
        .update_task_with_events("default", "bob", fake_task, evts)
        .await;
    assert!(
        result.is_err(),
        "Wrong owner should fail for update_task_with_events"
    );
}

/// AT-006: Tenant isolation for atomic operations.
pub async fn test_atomic_tenant_isolation(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    // Create tasks under different tenants
    let task_a = make_task("at-tenant-1", "ctx-1");
    let task_b = make_task("at-tenant-1", "ctx-1"); // Same task ID, different tenant

    atomic
        .create_task_with_events(
            "tenant-a",
            "owner-1",
            task_a,
            vec![make_status_event_for("at-tenant-1", "ctx-1", "SUBMITTED_A")],
        )
        .await
        .unwrap();

    atomic
        .create_task_with_events(
            "tenant-b",
            "owner-1",
            task_b,
            vec![make_status_event_for("at-tenant-1", "ctx-1", "SUBMITTED_B")],
        )
        .await
        .unwrap();

    // Events are isolated by tenant
    let a_events = events
        .get_events_after("tenant-a", "at-tenant-1", 0)
        .await
        .unwrap();
    let b_events = events
        .get_events_after("tenant-b", "at-tenant-1", 0)
        .await
        .unwrap();
    assert_eq!(a_events.len(), 1);
    assert_eq!(b_events.len(), 1);

    // Tasks are isolated by tenant
    let a_task = tasks
        .get_task("tenant-a", "at-tenant-1", "owner-1", None)
        .await
        .unwrap();
    let b_task = tasks
        .get_task("tenant-b", "at-tenant-1", "owner-1", None)
        .await
        .unwrap();
    assert!(a_task.is_some());
    assert!(b_task.is_some());

    // Cross-tenant invisible
    let cross = tasks
        .get_task("tenant-a", "at-tenant-1", "owner-1", None)
        .await
        .unwrap();
    assert!(cross.is_some()); // Own tenant visible
    let wrong_tenant_events = events
        .get_events_after("tenant-c", "at-tenant-1", 0)
        .await
        .unwrap();
    assert!(wrong_tenant_events.is_empty()); // Non-existent tenant has no events
}

/// AT-007: create_task_with_events with empty events vec creates task but no events.
pub async fn test_atomic_create_with_empty_events(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("at-empty-1", "ctx-1");
    let (created, seqs) = atomic
        .create_task_with_events("default", "owner-1", task, vec![])
        .await
        .unwrap();

    assert_eq!(created.id(), "at-empty-1");
    assert!(seqs.is_empty());

    // Task exists
    let fetched = tasks
        .get_task("default", "at-empty-1", "owner-1", None)
        .await
        .unwrap();
    assert!(fetched.is_some());

    // No events
    let stored = events
        .get_events_after("default", "at-empty-1", 0)
        .await
        .unwrap();
    assert!(stored.is_empty());
}

/// AT-008: Event sequences continue correctly across atomic and non-atomic operations
/// under serial access.
pub async fn test_atomic_sequence_continuity(
    atomic: &dyn A2aAtomicStore,
    events: &dyn A2aEventStore,
) {
    // Create task with 1 event via atomic
    let task = make_task("at-seq-1", "ctx-1");
    let (_, seqs) = atomic
        .create_task_with_events(
            "default",
            "owner-1",
            task,
            vec![make_status_event_for("at-seq-1", "ctx-1", "SUBMITTED")],
        )
        .await
        .unwrap();
    assert_eq!(seqs, vec![1]);

    // Append event directly via event store
    let seq = events
        .append_event("default", "at-seq-1", make_status_event("WORKING"))
        .await
        .unwrap();
    assert_eq!(seq, 2);

    // Atomic update with event — should continue from 3
    let mut task2 = make_task("at-seq-1", "ctx-1");
    task2.set_status(TaskStatus::new(TaskState::Working));
    task2.complete();
    let seqs2 = atomic
        .update_task_with_events(
            "default",
            "owner-1",
            task2,
            vec![make_status_event_for("at-seq-1", "ctx-1", "COMPLETED")],
        )
        .await
        .unwrap();
    assert_eq!(seqs2, vec![3]);

    // Verify all 3 events in order
    let all = events
        .get_events_after("default", "at-seq-1", 0)
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].0, 1);
    assert_eq!(all[1].0, 2);
    assert_eq!(all[2].0, 3);
}

/// AT-009: Concurrent atomic and non-atomic event appends produce unique, monotonic sequences.
///
/// This test requires `Arc`-wrapped storage, so it takes concrete types
/// rather than trait objects. Backend-specific test modules can call it
/// with their own storage type.
pub async fn test_atomic_concurrent_sequence_integrity<S>(storage: std::sync::Arc<S>)
where
    S: A2aAtomicStore + A2aEventStore + A2aTaskStorage + Send + Sync + 'static,
{
    // Create task first
    let task = make_task("at-conc-1", "ctx-1");
    storage
        .create_task("default", "owner-1", task)
        .await
        .unwrap();

    let total_atomic = 10usize;
    let total_non_atomic = 10usize;
    let mut handles = Vec::new();

    // Spawn concurrent atomic event appends (via update_task_with_events)
    for _ in 0..total_atomic {
        let s = storage.clone();
        handles.push(tokio::spawn(async move {
            // Read current task, append events atomically
            let task = s
                .get_task("default", "at-conc-1", "owner-1", None)
                .await
                .unwrap()
                .unwrap();
            let evts = vec![make_status_event("atomic")];
            s.update_task_with_events("default", "owner-1", task, evts)
                .await
                .unwrap()
        }));
    }

    // Spawn concurrent non-atomic event appends
    for _ in 0..total_non_atomic {
        let s = storage.clone();
        handles.push(tokio::spawn(async move {
            let seq = s
                .append_event("default", "at-conc-1", make_status_event("non-atomic"))
                .await
                .unwrap();
            vec![seq]
        }));
    }

    // Collect all assigned sequences
    let mut all_seqs = Vec::new();
    for handle in handles {
        let seqs = handle.await.unwrap();
        all_seqs.extend(seqs);
    }

    // All sequences must be unique
    all_seqs.sort();
    let before_dedup = all_seqs.len();
    all_seqs.dedup();
    assert_eq!(
        all_seqs.len(),
        before_dedup,
        "All sequences must be unique — found duplicates"
    );

    // Total must match
    assert_eq!(
        all_seqs.len(),
        total_atomic + total_non_atomic,
        "Expected {} events, got {}",
        total_atomic + total_non_atomic,
        all_seqs.len()
    );

    // Events in store must match
    let stored = storage
        .get_events_after("default", "at-conc-1", 0)
        .await
        .unwrap();
    assert_eq!(stored.len(), total_atomic + total_non_atomic);

    // Sequences in store must be monotonically ordered
    for window in stored.windows(2) {
        assert!(
            window[0].0 < window[1].0,
            "Events must be monotonically ordered in store: {} >= {}",
            window[0].0,
            window[1].0,
        );
    }
}

// =========================================================
// Terminal-write CAS: single-terminal-writer parity
// =========================================================
//
// For each backend, `A2aAtomicStore::update_task_status_with_events` MUST:
// - accept exactly one terminal write per task,
// - return `A2aStorageError::TerminalStateAlreadySet` to all other
//   concurrent terminal-write attempts,
// - NOT append events from losing calls to the event store,
// - keep the task's persisted state equal to the winner's write.
//
// `InvalidTransition` MUST remain a distinct variant (non-terminal
// illegal transitions), not be conflated with `TerminalStateAlreadySet`.

use std::sync::Arc;

/// Need an Arc-friendly view of the backend so spawned tasks can share
/// it without cloning the underlying struct. Each backend's test entry
/// point wraps its storage in `Arc` before calling these helpers.
pub async fn test_terminal_cas_single_winner_on_concurrent_terminals(
    atomic: Arc<dyn A2aAtomicStore>,
    tasks: Arc<dyn A2aTaskStorage>,
    events: Arc<dyn A2aEventStore>,
) {
    // Setup: create task in Submitted state, advance to Working.
    let task = make_task("cas-1", "ctx-cas");
    tasks
        .create_task("default", "owner-cas", task)
        .await
        .unwrap();
    let prep_events = vec![make_status_event_for(
        "cas-1",
        "ctx-cas",
        "TASK_STATE_WORKING",
    )];
    atomic
        .update_task_status_with_events(
            "default",
            "cas-1",
            "owner-cas",
            TaskStatus::new(TaskState::Working),
            prep_events,
        )
        .await
        .unwrap();

    // Event sequence at race start
    let pre_race_events = events
        .get_events_after("default", "cas-1", 0)
        .await
        .unwrap();
    let pre_race_count = pre_race_events.len();

    // Race three concurrent terminal writers: Completed, Failed, Canceled.
    // Per the A2A v1.0 state machine, Working → { Completed, Failed,
    // Canceled, InputRequired, AuthRequired } are the permitted exits;
    // REJECTED is only reachable from Submitted (refuse-at-intake). With
    // all three candidates being spec-valid Working-exits, the winner is
    // decided solely by the atomic store's CAS.
    let terminals = [TaskState::Completed, TaskState::Failed, TaskState::Canceled];
    let mut handles = Vec::with_capacity(terminals.len());
    let barrier = Arc::new(tokio::sync::Barrier::new(terminals.len() + 1));
    for (i, terminal) in terminals.into_iter().enumerate() {
        let atomic = Arc::clone(&atomic);
        let barrier = Arc::clone(&barrier);
        let evt = make_status_event_for("cas-1", "ctx-cas", terminal.wire_name());
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let result = atomic
                .update_task_status_with_events(
                    "default",
                    "cas-1",
                    "owner-cas",
                    TaskStatus::new(terminal),
                    vec![evt],
                )
                .await;
            (i, terminal, result)
        }));
    }
    // Release all racers simultaneously.
    barrier.wait().await;

    let mut winners = Vec::new();
    let mut losers = Vec::new();
    for handle in handles {
        let (_i, terminal, result) = handle.await.unwrap();
        match result {
            Ok((task, seqs)) => winners.push((terminal, task, seqs)),
            Err(crate::storage::A2aStorageError::TerminalStateAlreadySet {
                task_id,
                current_state,
            }) => {
                losers.push((terminal, task_id, current_state));
            }
            Err(other) => {
                panic!("unexpected error from terminal-CAS attempt ({terminal:?}): {other:?}")
            }
        }
    }

    // Exactly one winner, rest lose with TerminalStateAlreadySet.
    assert_eq!(winners.len(), 1, "exactly one terminal write must win");
    assert_eq!(
        losers.len(),
        terminals.len() - 1,
        "all non-winners must surface TerminalStateAlreadySet"
    );

    let (winning_terminal, _winning_task, winning_seqs) = &winners[0];
    assert_eq!(winning_seqs.len(), 1, "winner appended exactly one event");

    // Losers' `current_state` points at the winning terminal's wire name.
    // Under READ-COMMITTED-ish timing, the loser may have read a stale
    // state before the winner committed; but the CAS detection path always
    // re-reads after the failed UPDATE to classify the failure. Either way,
    // losers must report A TERMINAL state.
    let terminal_wire_names = [
        "TASK_STATE_COMPLETED",
        "TASK_STATE_FAILED",
        "TASK_STATE_CANCELED",
    ];
    for (_t, task_id, current_state) in &losers {
        assert_eq!(task_id, "cas-1", "loser should carry the task_id");
        assert!(
            terminal_wire_names.contains(&current_state.as_str()),
            "loser's current_state must be a terminal wire name: got {current_state}"
        );
    }

    // Persisted state matches the winner.
    let fetched = tasks
        .get_task("default", "cas-1", "owner-cas", None)
        .await
        .unwrap()
        .expect("task still exists");
    let persisted_state = fetched.status().unwrap().state().unwrap();
    assert_eq!(
        persisted_state, *winning_terminal,
        "persisted state must equal winner's write"
    );

    // Event store holds exactly one additional event (the winner's).
    let post_race_events = events
        .get_events_after("default", "cas-1", 0)
        .await
        .unwrap();
    assert_eq!(
        post_race_events.len(),
        pre_race_count + 1,
        "exactly one terminal event appended; losers must NOT persist events"
    );
}

/// AT-CAS-001b: same race from SUBMITTED, proving REJECTED participates
/// in the single-terminal-writer CAS.
///
/// The first race (`test_terminal_cas_single_winner_on_concurrent_terminals`)
/// starts from WORKING, where the valid terminal exits are COMPLETED /
/// FAILED / CANCELED — REJECTED is not a legal exit from WORKING per the
/// A2A v1.0 state machine (only from SUBMITTED). This test covers the gap:
/// race FAILED / CANCELED / REJECTED from SUBMITTED, proving that all four
/// terminal variants (COMPLETED covered in the other test, FAILED /
/// CANCELED / REJECTED here) participate in the CAS invariant.
pub async fn test_terminal_cas_single_winner_from_submitted_includes_rejected(
    atomic: Arc<dyn A2aAtomicStore>,
    tasks: Arc<dyn A2aTaskStorage>,
    events: Arc<dyn A2aEventStore>,
) {
    // Create task in SUBMITTED (no state transition needed; `create_task`
    // defaults to SUBMITTED).
    let task = make_task("cas-sub-1", "ctx-cas-sub");
    tasks
        .create_task("default", "owner-cas-sub", task)
        .await
        .unwrap();

    let pre_race_events = events
        .get_events_after("default", "cas-sub-1", 0)
        .await
        .unwrap();
    let pre_race_count = pre_race_events.len();

    // All three are valid terminal exits from SUBMITTED per the state
    // machine (SUBMITTED → { Working, Rejected, Failed, Canceled }).
    let terminals = [TaskState::Rejected, TaskState::Failed, TaskState::Canceled];
    let mut handles = Vec::with_capacity(terminals.len());
    let barrier = Arc::new(tokio::sync::Barrier::new(terminals.len() + 1));
    for (i, terminal) in terminals.into_iter().enumerate() {
        let atomic = Arc::clone(&atomic);
        let barrier = Arc::clone(&barrier);
        let evt = make_status_event_for("cas-sub-1", "ctx-cas-sub", terminal.wire_name());
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let result = atomic
                .update_task_status_with_events(
                    "default",
                    "cas-sub-1",
                    "owner-cas-sub",
                    TaskStatus::new(terminal),
                    vec![evt],
                )
                .await;
            (i, terminal, result)
        }));
    }
    barrier.wait().await;

    let mut winners = Vec::new();
    let mut losers = Vec::new();
    for handle in handles {
        let (_i, terminal, result) = handle.await.unwrap();
        match result {
            Ok((task, seqs)) => winners.push((terminal, task, seqs)),
            Err(crate::storage::A2aStorageError::TerminalStateAlreadySet {
                task_id,
                current_state,
            }) => losers.push((terminal, task_id, current_state)),
            Err(other) => panic!(
                "unexpected error from terminal-CAS attempt ({terminal:?}) from SUBMITTED: {other:?}"
            ),
        }
    }

    assert_eq!(
        winners.len(),
        1,
        "exactly one terminal write must win from SUBMITTED"
    );
    assert_eq!(
        losers.len(),
        terminals.len() - 1,
        "all non-winners must surface TerminalStateAlreadySet"
    );

    let (winning_terminal, _winning_task, winning_seqs) = &winners[0];
    assert_eq!(winning_seqs.len(), 1, "winner appended exactly one event");

    // Explicit invariant: REJECTED either wins or is one of the
    // CAS losers — but never a non-CAS error class. This is the
    // property that was previously unproven.
    let rejected_outcome_ok = winners.iter().any(|(t, _, _)| *t == TaskState::Rejected)
        || losers.iter().any(|(t, _, _)| *t == TaskState::Rejected);
    assert!(
        rejected_outcome_ok,
        "REJECTED must participate in the CAS race — either as the winner or a TerminalStateAlreadySet loser"
    );

    let terminal_wire_names = [
        "TASK_STATE_FAILED",
        "TASK_STATE_CANCELED",
        "TASK_STATE_REJECTED",
    ];
    for (_t, task_id, current_state) in &losers {
        assert_eq!(task_id, "cas-sub-1", "loser carries the task_id");
        assert!(
            terminal_wire_names.contains(&current_state.as_str()),
            "loser current_state must be a terminal wire name from the racing set: got {current_state}"
        );
    }

    let fetched = tasks
        .get_task("default", "cas-sub-1", "owner-cas-sub", None)
        .await
        .unwrap()
        .expect("task still exists");
    assert_eq!(
        fetched.status().unwrap().state().unwrap(),
        *winning_terminal,
        "persisted state matches winner"
    );

    let post_race_events = events
        .get_events_after("default", "cas-sub-1", 0)
        .await
        .unwrap();
    assert_eq!(
        post_race_events.len(),
        pre_race_count + 1,
        "exactly one terminal event appended; losers must NOT persist events"
    );
}

/// AT-CAS-002: terminal-already-set rejects a follow-up terminal write
/// sequentially, not just under race. Sanity check that the CAS contract
/// is not only about concurrency — a later write to a terminal row also
/// fails with TerminalStateAlreadySet.
pub async fn test_terminal_cas_rejects_sequential_second_terminal(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("cas-seq-1", "ctx-cas-seq");
    tasks
        .create_task("default", "owner-seq", task)
        .await
        .unwrap();
    atomic
        .update_task_status_with_events(
            "default",
            "cas-seq-1",
            "owner-seq",
            TaskStatus::new(TaskState::Working),
            vec![make_status_event_for(
                "cas-seq-1",
                "ctx-cas-seq",
                "TASK_STATE_WORKING",
            )],
        )
        .await
        .unwrap();
    atomic
        .update_task_status_with_events(
            "default",
            "cas-seq-1",
            "owner-seq",
            TaskStatus::new(TaskState::Completed),
            vec![make_status_event_for(
                "cas-seq-1",
                "ctx-cas-seq",
                "TASK_STATE_COMPLETED",
            )],
        )
        .await
        .unwrap();

    let event_count_after_first_terminal = events
        .get_events_after("default", "cas-seq-1", 0)
        .await
        .unwrap()
        .len();

    // Second terminal — must fail.
    let second = atomic
        .update_task_status_with_events(
            "default",
            "cas-seq-1",
            "owner-seq",
            TaskStatus::new(TaskState::Canceled),
            vec![make_status_event_for(
                "cas-seq-1",
                "ctx-cas-seq",
                "TASK_STATE_CANCELED",
            )],
        )
        .await;
    match second {
        Err(crate::storage::A2aStorageError::TerminalStateAlreadySet {
            task_id,
            current_state,
        }) => {
            assert_eq!(task_id, "cas-seq-1");
            assert_eq!(current_state, "TASK_STATE_COMPLETED");
        }
        other => panic!("expected TerminalStateAlreadySet on second terminal write, got {other:?}"),
    }

    // No new event appended.
    let final_events = events
        .get_events_after("default", "cas-seq-1", 0)
        .await
        .unwrap();
    assert_eq!(
        final_events.len(),
        event_count_after_first_terminal,
        "second-terminal loser must not persist events"
    );
}

/// Terminal-preservation CAS on `update_task_with_events`: once the
/// persisted task is terminal, any subsequent full-task replacement
/// MUST be rejected with `TerminalStateAlreadySet` and MUST NOT
/// append any events.
///
/// This protects [`crate::event_sink::EventSink::emit_artifact`]'s
/// read-mutate-write path from silently overwriting a concurrently
/// committed terminal. Without this CAS, an artifact emit that read the
/// task while it was WORKING and wrote back after a terminal commit
/// would roll back the terminal.
pub async fn test_update_task_with_events_rejects_terminal_already_set(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    // Arrange: create task, move to WORKING, then commit a terminal.
    let task = make_task("upd-tpc-1", "ctx-upd-tpc");
    tasks
        .create_task("default", "owner-upd", task)
        .await
        .unwrap();
    atomic
        .update_task_status_with_events(
            "default",
            "upd-tpc-1",
            "owner-upd",
            TaskStatus::new(TaskState::Working),
            vec![make_status_event_for(
                "upd-tpc-1",
                "ctx-upd-tpc",
                "TASK_STATE_WORKING",
            )],
        )
        .await
        .unwrap();
    atomic
        .update_task_status_with_events(
            "default",
            "upd-tpc-1",
            "owner-upd",
            TaskStatus::new(TaskState::Completed),
            vec![make_status_event_for(
                "upd-tpc-1",
                "ctx-upd-tpc",
                "TASK_STATE_COMPLETED",
            )],
        )
        .await
        .unwrap();

    let event_count_before = events
        .get_events_after("default", "upd-tpc-1", 0)
        .await
        .unwrap()
        .len();

    // Act: attempt a full-task replacement that pretends the task is still
    // WORKING — the exact shape of the EventSink::emit_artifact
    // read-mutate-write race. The argument task carries WORKING;
    // the persisted task is COMPLETED.
    let stale =
        Task::new("upd-tpc-1", TaskStatus::new(TaskState::Working)).with_context_id("ctx-upd-tpc");
    let result = atomic
        .update_task_with_events(
            "default",
            "owner-upd",
            stale,
            vec![make_status_event_for(
                "upd-tpc-1",
                "ctx-upd-tpc",
                "TASK_STATE_WORKING",
            )],
        )
        .await;

    // Assert: rejected with TerminalStateAlreadySet and the persisted
    // state reported in proto wire form.
    match result {
        Err(crate::storage::A2aStorageError::TerminalStateAlreadySet {
            task_id,
            current_state,
        }) => {
            assert_eq!(task_id, "upd-tpc-1");
            assert_eq!(current_state, "TASK_STATE_COMPLETED");
        }
        Ok(_) => panic!(
            "update_task_with_events must reject writes to a task whose \
             persisted state is terminal"
        ),
        Err(other) => panic!("expected TerminalStateAlreadySet, got {other:?}"),
    }

    // Assert: no events committed by the rejected write.
    let event_count_after = events
        .get_events_after("default", "upd-tpc-1", 0)
        .await
        .unwrap()
        .len();
    assert_eq!(
        event_count_after, event_count_before,
        "rejected update_task_with_events must not append events"
    );

    // Assert: persisted task state is unchanged.
    let persisted = tasks
        .get_task("default", "upd-tpc-1", "owner-upd", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.status().unwrap().state().unwrap(),
        TaskState::Completed,
        "rejected update_task_with_events must not mutate task state"
    );
}

// =========================================================
// cancel-marker parity
// =========================================================

/// CS-001: `set_cancel_requested` + `supervisor_get_cancel_requested`
/// round-trip. After set, the marker is observable via the supervisor
/// read path.
pub async fn test_cancel_marker_roundtrip(
    tasks: &dyn A2aTaskStorage,
    supervisor: &dyn crate::storage::A2aCancellationSupervisor,
) {
    let task = make_task("cm-rt-1", "ctx");
    tasks
        .create_task("default", "owner-cm", task)
        .await
        .unwrap();
    // Advance to Working so the marker write is eligible.
    tasks
        .update_task_status(
            "default",
            "cm-rt-1",
            "owner-cm",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();

    // Before: marker is false.
    assert!(
        !supervisor
            .supervisor_get_cancel_requested("default", "cm-rt-1")
            .await
            .unwrap()
    );

    // Set the marker (owner-scoped).
    tasks
        .set_cancel_requested("default", "cm-rt-1", "owner-cm")
        .await
        .unwrap();

    // After: marker is true.
    assert!(
        supervisor
            .supervisor_get_cancel_requested("default", "cm-rt-1")
            .await
            .unwrap()
    );

    // Idempotent: setting again is a successful no-op.
    tasks
        .set_cancel_requested("default", "cm-rt-1", "owner-cm")
        .await
        .unwrap();
    assert!(
        supervisor
            .supervisor_get_cancel_requested("default", "cm-rt-1")
            .await
            .unwrap()
    );
}

/// CS-002: `supervisor_list_cancel_requested` returns only the marked
/// subset and excludes terminal tasks. Tests the batch API parity.
pub async fn test_supervisor_list_cancel_requested_parity(
    tasks: &dyn A2aTaskStorage,
    atomic: &dyn A2aAtomicStore,
    supervisor: &dyn crate::storage::A2aCancellationSupervisor,
) {
    // Create 4 tasks: t1 marked+Working, t2 unmarked+Working,
    // t3 marked+Completed (terminal → excluded), t4 nonexistent.
    for id in ["cm-list-1", "cm-list-2", "cm-list-3"] {
        let task = make_task(id, "ctx-list");
        tasks
            .create_task("default", "owner-list", task)
            .await
            .unwrap();
        // Advance each into Working so we can mark and set terminal later.
        atomic
            .update_task_status_with_events(
                "default",
                id,
                "owner-list",
                TaskStatus::new(TaskState::Working),
                vec![],
            )
            .await
            .unwrap();
    }

    // Mark t1 and t3.
    tasks
        .set_cancel_requested("default", "cm-list-1", "owner-list")
        .await
        .unwrap();
    tasks
        .set_cancel_requested("default", "cm-list-3", "owner-list")
        .await
        .unwrap();
    // Transition t3 to COMPLETED.
    atomic
        .update_task_status_with_events(
            "default",
            "cm-list-3",
            "owner-list",
            TaskStatus::new(TaskState::Completed),
            vec![],
        )
        .await
        .unwrap();

    let result = supervisor
        .supervisor_list_cancel_requested(
            "default",
            &[
                "cm-list-1".to_string(),
                "cm-list-2".to_string(),
                "cm-list-3".to_string(),
                "cm-list-4".to_string(),
            ],
        )
        .await
        .unwrap();

    // Only t1 is marked AND non-terminal. t2 unmarked, t3 terminal, t4 absent.
    assert_eq!(result, vec!["cm-list-1".to_string()]);
}

/// Seed one task per state for `tenant`, ids `{prefix}-{index}`, owners
/// alternating by `offset`. Returns `(task_id, state, owner, context_id)`.
async fn seed_one_task_per_state(
    tasks: &dyn A2aTaskStorage,
    atomic: &dyn A2aAtomicStore,
    tenant: &str,
    prefix: &str,
    offset: usize,
) -> Vec<(String, TaskState, String, String)> {
    let owners = ["owner-lease-1", "owner-lease-2"];
    let states = [
        TaskState::Submitted,
        TaskState::Working,
        TaskState::InputRequired,
        TaskState::AuthRequired,
        TaskState::Completed,
        TaskState::Failed,
        TaskState::Canceled,
        TaskState::Rejected,
    ];
    let mut seeded = Vec::new();
    for (si, state) in states.iter().enumerate() {
        let owner = owners[(offset + si) % owners.len()];
        let task_id = format!("{prefix}-{si}");
        let context_id = format!("ctx-{prefix}-{si}");
        tasks
            .create_task(tenant, owner, make_task(&task_id, &context_id))
            .await
            .unwrap();
        if *state != TaskState::Submitted {
            atomic
                .update_task_status_with_events(
                    tenant,
                    &task_id,
                    owner,
                    TaskStatus::new(TaskState::Working),
                    vec![],
                )
                .await
                .unwrap();
        }
        if !matches!(state, TaskState::Submitted | TaskState::Working) {
            atomic
                .update_task_status_with_events(
                    tenant,
                    &task_id,
                    owner,
                    TaskStatus::new(*state),
                    vec![],
                )
                .await
                .unwrap();
        }
        seeded.push((task_id, *state, owner.to_string(), context_id));
    }
    seeded
}

/// Idle client-held listing parity. Returns exactly the INPUT_REQUIRED and
/// AUTH_REQUIRED tasks whose status timestamp is earlier than the cutoff,
/// across tenants and owners, and at most `limit` of them. Tenant A is
/// seeded before the cutoff and tenant B after it. The listing is
/// store-wide, so assertions are restricted to this run's tenants.
pub async fn test_supervisor_idle_client_held_parity(
    tasks: &dyn A2aTaskStorage,
    atomic: &dyn A2aAtomicStore,
    supervisor: &dyn crate::storage::A2aCancellationSupervisor,
) {
    let run = uuid::Uuid::now_v7().simple().to_string();
    let tenants = [format!("idle-a-{run}"), format!("idle-b-{run}")];
    let seeded_a = seed_one_task_per_state(tasks, atomic, &tenants[0], "idle-0", 0).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let cutoff = chrono::Utc::now().timestamp_micros();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let seeded_b = seed_one_task_per_state(tasks, atomic, &tenants[1], "idle-1", 1).await;

    // A lease on a client-held and on a terminal task must not add rows
    // (on DynamoDB a lease is a separate item in the tasks table).
    for (id, state, _, _) in &seeded_a {
        if matches!(state, TaskState::InputRequired | TaskState::Completed) {
            supervisor
                .supervisor_renew_executor_leases(&tenants[0], std::slice::from_ref(id), Some(1))
                .await
                .unwrap();
        }
    }

    let tenants = &tenants;
    let list = |before: i64, limit: usize| async move {
        let mut listed: Vec<(String, String, String, String)> = supervisor
            .supervisor_list_idle_client_held_tasks(before, limit)
            .await
            .unwrap()
            .into_iter()
            .filter(|t| tenants.contains(&t.tenant))
            .map(|t| (t.tenant, t.task_id, t.owner, t.context_id))
            .collect();
        listed.sort();
        listed
    };
    let client_held = |tenant: &str, seeded: &[(String, TaskState, String, String)]| {
        seeded
            .iter()
            .filter(|t| matches!(t.1, TaskState::InputRequired | TaskState::AuthRequired))
            .map(|t| (tenant.to_string(), t.0.clone(), t.2.clone(), t.3.clone()))
            .collect::<Vec<_>>()
    };

    let mut expected = client_held(&tenants[0], &seeded_a);
    expected.sort();
    assert_eq!(
        list(cutoff, usize::MAX).await,
        expected,
        "only client-held tasks older than the cutoff are listed"
    );

    let later = chrono::Utc::now().timestamp_micros() + 60_000_000;
    let mut expected_all = client_held(&tenants[0], &seeded_a);
    expected_all.extend(client_held(&tenants[1], &seeded_b));
    expected_all.sort();
    assert_eq!(list(later, usize::MAX).await, expected_all);

    let earlier = chrono::Utc::now().timestamp_micros() - 3_600_000_000;
    assert!(list(earlier, usize::MAX).await.is_empty());

    // At least four tasks qualify store-wide, so a limit of one returns
    // exactly one.
    let limited = supervisor
        .supervisor_list_idle_client_held_tasks(later, 1)
        .await
        .unwrap();
    assert_eq!(limited.len(), 1, "the listing honours its limit");
}

/// Executor lease parity. Renewal is scoped to its tenant and never
/// creates a task. The expired-lease listing returns exactly the
/// SUBMITTED or WORKING tasks whose lease is earlier than `now`, across
/// tenants and owners: not a task without a lease, not a live or
/// boundary lease, and not a client-held or terminal task even with an
/// expired lease. The listing is store-wide, so the assertion is
/// restricted to this run's uniquely named tenants.
pub async fn test_supervisor_executor_lease_parity(
    tasks: &dyn A2aTaskStorage,
    atomic: &dyn A2aAtomicStore,
    supervisor: &dyn crate::storage::A2aCancellationSupervisor,
) {
    const NOW: i64 = 1_000;
    let run = uuid::Uuid::now_v7().simple().to_string();
    let tenants = [format!("lease-a-{run}"), format!("lease-b-{run}")];
    let seeded_a = seed_one_task_per_state(tasks, atomic, &tenants[0], "lease-0", 0).await;
    let seeded_b = seed_one_task_per_state(tasks, atomic, &tenants[1], "lease-1", 1).await;
    let ids = |seeded: &[(String, TaskState, String, String)]| {
        seeded.iter().map(|t| t.0.clone()).collect::<Vec<_>>()
    };
    let held = |state: &TaskState| matches!(state, TaskState::Submitted | TaskState::Working);
    let list = || async {
        let mut listed: Vec<(String, String, String, String)> = supervisor
            .supervisor_list_expired_executor_leases(NOW)
            .await
            .unwrap()
            .into_iter()
            .filter(|t| tenants.contains(&t.tenant))
            .map(|t| (t.tenant, t.task_id, t.owner, t.context_id))
            .collect();
        listed.sort();
        listed
    };

    // No task has a lease yet.
    assert!(
        list().await.is_empty(),
        "a task without a lease is never listed"
    );

    // Tenant A's ids renewed against tenant B create nothing and lease
    // nothing there: the ids exist only in A.
    let mut foreign = ids(&seeded_a);
    foreign.push("lease-missing".to_string());
    supervisor
        .supervisor_renew_executor_leases(&tenants[1], &foreign, Some(NOW - 1))
        .await
        .unwrap();
    assert!(list().await.is_empty(), "renewal is scoped to its tenant");
    assert!(
        tasks
            .get_task(&tenants[1], "lease-missing", "owner-lease-1", None)
            .await
            .unwrap()
            .is_none(),
        "renewing an unknown id must not create a task"
    );

    // Tenant A: every state gets an expired lease. Only the executor-held
    // states are listed.
    supervisor
        .supervisor_renew_executor_leases(&tenants[0], &ids(&seeded_a), Some(NOW - 1))
        .await
        .unwrap();
    let mut expected: Vec<(String, String, String, String)> = seeded_a
        .iter()
        .filter(|t| held(&t.1))
        .map(|t| (tenants[0].clone(), t.0.clone(), t.2.clone(), t.3.clone()))
        .collect();
    expected.sort();
    assert_eq!(expected.len(), 2);
    assert_eq!(list().await, expected);

    // Tenant B: a live lease and a lease exactly at `now` are not expired.
    supervisor
        .supervisor_renew_executor_leases(&tenants[1], &ids(&seeded_b), Some(NOW + 1_000_000))
        .await
        .unwrap();
    supervisor
        .supervisor_renew_executor_leases(&tenants[1], &[seeded_b[1].0.clone()], Some(NOW))
        .await
        .unwrap();
    assert_eq!(
        list().await,
        expected,
        "live and boundary leases are not expired"
    );

    // Renewal overwrites: expiring tenant B's leases lists its held tasks.
    supervisor
        .supervisor_renew_executor_leases(&tenants[1], &ids(&seeded_b), Some(NOW - 1))
        .await
        .unwrap();
    expected.extend(
        seeded_b
            .iter()
            .filter(|t| held(&t.1))
            .map(|t| (tenants[1].clone(), t.0.clone(), t.2.clone(), t.3.clone())),
    );
    expected.sort();
    assert_eq!(list().await, expected);

    // Task writes leave a lease unchanged, and `None` clears it. A
    // SUBMITTED task keeps its expired lease through a status write, an
    // artifact write, a message append and a full task replacement.
    let tenant = format!("lease-c-{run}");
    let owner = "owner-lease-1";
    tasks
        .create_task(&tenant, owner, make_task("lease-w", "ctx-lease-w"))
        .await
        .unwrap();
    supervisor
        .supervisor_renew_executor_leases(&tenant, &["lease-w".to_string()], Some(NOW - 1))
        .await
        .unwrap();
    let listed = || async {
        supervisor
            .supervisor_list_expired_executor_leases(NOW)
            .await
            .unwrap()
            .into_iter()
            .filter(|t| t.tenant == tenant)
            .map(|t| t.task_id)
            .collect::<Vec<_>>()
    };
    let expected = vec!["lease-w".to_string()];
    assert_eq!(listed().await, expected);
    atomic
        .update_task_status_with_events(
            &tenant,
            "lease-w",
            owner,
            TaskStatus::new(TaskState::Working),
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(listed().await, expected, "a status write keeps the lease");
    tasks
        .append_message(&tenant, "lease-w", owner, make_message("lease-m", "hi"))
        .await
        .unwrap();
    assert_eq!(listed().await, expected, "a message append keeps the lease");
    tasks
        .append_artifact(
            &tenant,
            "lease-w",
            owner,
            turul_a2a_types::Artifact::new("lease-art", vec![turul_a2a_types::Part::text("x")]),
            false,
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        listed().await,
        expected,
        "an artifact write keeps the lease"
    );
    let task = tasks
        .get_task(&tenant, "lease-w", owner, None)
        .await
        .unwrap()
        .unwrap();
    tasks.update_task(&tenant, owner, task).await.unwrap();
    assert_eq!(listed().await, expected, "a full update keeps the lease");

    supervisor
        .supervisor_renew_executor_leases(&tenant, &["lease-w".to_string()], None)
        .await
        .unwrap();
    assert!(listed().await.is_empty(), "a cleared lease is never listed");
    supervisor
        .supervisor_renew_executor_leases(&tenant, &["lease-missing".to_string()], None)
        .await
        .unwrap();
}

/// Terminal-only task retention. With every task past the task TTL,
/// `cleanup_expired` deletes the terminal tasks and keeps the
/// SUBMITTED, WORKING, INPUT_REQUIRED and AUTH_REQUIRED ones; expired
/// events are deleted whatever their task's state.
///
/// Call with a store configured for a 1-second task and event TTL.
pub async fn test_cleanup_reaps_only_terminal_tasks(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let states = [
        TaskState::Submitted,
        TaskState::Working,
        TaskState::InputRequired,
        TaskState::AuthRequired,
        TaskState::Completed,
        TaskState::Failed,
        TaskState::Canceled,
        TaskState::Rejected,
    ];
    let mut ids = Vec::new();
    for (i, state) in states.iter().enumerate() {
        let id = format!("ttl-state-{i}");
        let context_id = format!("ctx-ttl-state-{i}");
        atomic
            .create_task_with_events(
                "default",
                "owner-ttl",
                make_task(&id, &context_id),
                vec![make_status_event_for(
                    &id,
                    &context_id,
                    "TASK_STATE_SUBMITTED",
                )],
            )
            .await
            .unwrap();
        if *state != TaskState::Submitted {
            atomic
                .update_task_status_with_events(
                    "default",
                    &id,
                    "owner-ttl",
                    TaskStatus::new(TaskState::Working),
                    vec![],
                )
                .await
                .unwrap();
        }
        if !matches!(state, TaskState::Submitted | TaskState::Working) {
            atomic
                .update_task_status_with_events(
                    "default",
                    &id,
                    "owner-ttl",
                    TaskStatus::new(*state),
                    vec![],
                )
                .await
                .unwrap();
        }
        ids.push((id, *state));
    }

    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;

    let deleted = events.cleanup_expired().await.unwrap();
    assert_eq!(
        deleted,
        4 + states.len() as u64,
        "four terminal tasks and every task's event are deleted"
    );
    for (id, state) in &ids {
        let task = tasks
            .get_task("default", id, "owner-ttl", None)
            .await
            .unwrap();
        assert_eq!(
            task.is_some(),
            !turul_a2a_types::state_machine::is_terminal(*state),
            "{state:?} task retention"
        );
        assert!(
            events
                .get_events_after("default", id, 0)
                .await
                .unwrap()
                .is_empty(),
            "expired events of a {state:?} task are deleted"
        );
    }
}

/// AT-CAS-003: distinct error variants — `InvalidTransition` is NOT
/// conflated with `TerminalStateAlreadySet`. Callers that translate
/// atomic-store errors into executor-facing outcomes (for example,
/// `EventSink`'s sink-closed translation) rely on this distinction.
pub async fn test_invalid_transition_distinct_from_terminal_already_set(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
) {
    // Create task in Submitted. Then try to jump SUBMITTED → INPUT_REQUIRED,
    // which is NOT a valid state-machine transition (Submitted → Working is
    // the only non-terminal forward path). Expected: InvalidTransition,
    // NOT TerminalStateAlreadySet.
    let task = make_task("cas-dist-1", "ctx-dist");
    tasks
        .create_task("default", "owner-dist", task)
        .await
        .unwrap();

    let result = atomic
        .update_task_status_with_events(
            "default",
            "cas-dist-1",
            "owner-dist",
            TaskStatus::new(TaskState::InputRequired),
            vec![make_status_event_for(
                "cas-dist-1",
                "ctx-dist",
                "TASK_STATE_INPUT_REQUIRED",
            )],
        )
        .await;

    match result {
        Err(crate::storage::A2aStorageError::InvalidTransition {
            task_id,
            current,
            requested,
        }) => {
            assert_eq!(task_id, "cas-dist-1");
            assert_eq!(current, TaskState::Submitted);
            assert_eq!(requested, TaskState::InputRequired);
        }
        Err(crate::storage::A2aStorageError::TerminalStateAlreadySet { .. }) => {
            panic!(
                "illegal non-terminal transition must surface InvalidTransition, \
                    not TerminalStateAlreadySet"
            );
        }
        Err(other) => panic!("unexpected error: {other:?}"),
        Ok(_) => panic!("illegal transition must fail"),
    }
}

// =========================================================
// TTL / retention cleanup parity tests
//
// `cleanup_expired` is the single idempotent maintenance entry point.
// It reaps events and tasks by AGE against the store's configured TTLs
// and returns the total count deleted. An event is reaped by age alone;
// a task only once it is terminal and older than its TTL, so a live task
// survives however old. The store carries its own TTLs, so each backend
// wrapper constructs the store with the right retention before calling
// these helpers.
//
// DynamoDB exception: `cleanup_expired` returns 0 because expiry is
// engine-native via the `ttl` attribute, not application-driven. The
// DynamoDB wrappers assert the Ok(0) contract instead of deletion.
//
// Reap tests use a 1-second TTL and sleep past it. The sleep clears the
// whole-second timestamp granularity used by the in-memory and SQLite
// task-age comparisons, so the row is unambiguously outside the window.
// =========================================================

/// A task and an event written within a large TTL window survive
/// `cleanup_expired`, which deletes nothing and returns 0.
///
/// Call with a store configured for a long retention window (e.g.
/// `task_ttl_seconds`/`event_ttl_seconds` of an hour) so nothing is
/// old enough to reap.
pub async fn test_cleanup_survives_within_ttl(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("ttl-keep-1", "ctx-ttl");
    atomic
        .create_task_with_events(
            "default",
            "owner-ttl",
            task,
            vec![make_status_event_for(
                "ttl-keep-1",
                "ctx-ttl",
                "TASK_STATE_SUBMITTED",
            )],
        )
        .await
        .unwrap();

    let deleted = events.cleanup_expired().await.unwrap();
    assert_eq!(
        deleted, 0,
        "nothing is older than the TTL window, so cleanup must delete nothing"
    );

    let fetched = tasks
        .get_task("default", "ttl-keep-1", "owner-ttl", None)
        .await
        .unwrap();
    assert!(fetched.is_some(), "fresh task must survive cleanup");
    let stored = events
        .get_events_after("default", "ttl-keep-1", 0)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1, "fresh event must survive cleanup");
}

/// A terminal task and an event written before their TTL elapsed are both
/// reaped by `cleanup_expired`, and the returned count reflects both.
/// Covers the combined event+task deletion path and the deleted-count
/// contract.
///
/// Call with a store configured for a 1-second TTL on both events and
/// tasks. The helper sleeps past the window before invoking cleanup.
pub async fn test_cleanup_reaps_events_and_tasks_past_ttl(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("ttl-reap-1", "ctx-ttl");
    atomic
        .create_task_with_events(
            "default",
            "owner-ttl",
            task,
            vec![make_status_event_for(
                "ttl-reap-1",
                "ctx-ttl",
                "TASK_STATE_SUBMITTED",
            )],
        )
        .await
        .unwrap();
    for state in [TaskState::Working, TaskState::Completed] {
        atomic
            .update_task_status_with_events(
                "default",
                "ttl-reap-1",
                "owner-ttl",
                TaskStatus::new(state),
                vec![],
            )
            .await
            .unwrap();
    }

    // Sleep past the 1-second TTL window. The margin clears the
    // whole-second timestamp granularity used by in-memory and SQLite.
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;

    let deleted = events.cleanup_expired().await.unwrap();
    assert_eq!(
        deleted, 2,
        "both the expired event and the expired task must be reaped and counted"
    );

    let fetched = tasks
        .get_task("default", "ttl-reap-1", "owner-ttl", None)
        .await
        .unwrap();
    assert!(fetched.is_none(), "task older than TTL must be reaped");
    let stored = events
        .get_events_after("default", "ttl-reap-1", 0)
        .await
        .unwrap();
    assert!(stored.is_empty(), "event older than TTL must be reaped");

    // Idempotent: a second sweep finds nothing left.
    let again = events.cleanup_expired().await.unwrap();
    assert_eq!(again, 0, "cleanup_expired is idempotent");
}

/// A task that has reached a terminal state is reaped once it is older
/// than its TTL.
///
/// Call with a store configured for a 1-second task TTL.
pub async fn test_cleanup_reaps_terminal_task_past_ttl(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("ttl-term-1", "ctx-ttl");
    tasks
        .create_task("default", "owner-ttl", task)
        .await
        .unwrap();
    // Drive the task to a terminal state before it ages out.
    atomic
        .update_task_status_with_events(
            "default",
            "ttl-term-1",
            "owner-ttl",
            TaskStatus::new(TaskState::Working),
            vec![],
        )
        .await
        .unwrap();
    atomic
        .update_task_status_with_events(
            "default",
            "ttl-term-1",
            "owner-ttl",
            TaskStatus::new(TaskState::Completed),
            vec![],
        )
        .await
        .unwrap();

    // Confirm it is terminal before reaping.
    let before = tasks
        .get_task("default", "ttl-term-1", "owner-ttl", None)
        .await
        .unwrap()
        .expect("task exists before cleanup");
    assert_eq!(
        before.status().unwrap().state().unwrap(),
        TaskState::Completed
    );

    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;

    let deleted = events.cleanup_expired().await.unwrap();
    assert!(deleted >= 1, "terminal task older than TTL must be reaped");

    let fetched = tasks
        .get_task("default", "ttl-term-1", "owner-ttl", None)
        .await
        .unwrap();
    assert!(
        fetched.is_none(),
        "a terminal task older than TTL must be gone"
    );
}

/// Cleanup drains a backlog larger than the batch size in a single call.
/// Call with a store configured for a 1-second TTL and a `cleanup_batch_size`
/// smaller than the number of rows created here, so the batched delete loop
/// runs several iterations.
pub async fn test_cleanup_batched_drains_beyond_batch_size(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    const N: usize = 5;
    for i in 0..N {
        let id = format!("ttl-batch-{i}");
        let task = make_task(&id, "ctx-batch");
        atomic
            .create_task_with_events(
                "default",
                "owner-batch",
                task,
                vec![make_status_event_for(
                    &id,
                    "ctx-batch",
                    "TASK_STATE_SUBMITTED",
                )],
            )
            .await
            .unwrap();
        for state in [TaskState::Working, TaskState::Completed] {
            atomic
                .update_task_status_with_events(
                    "default",
                    &id,
                    "owner-batch",
                    TaskStatus::new(state),
                    vec![],
                )
                .await
                .unwrap();
        }
    }

    // Sleep past the 1-second TTL window. The margin clears the
    // whole-second timestamp granularity used by in-memory and SQLite.
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;

    // A single call drains the whole backlog even though the batch size
    // is smaller than the number of eligible rows.
    let deleted = events.cleanup_expired().await.unwrap();
    assert_eq!(
        deleted as usize,
        N * 2,
        "every expired task and its event must be reaped across multiple batches"
    );

    for i in 0..N {
        let id = format!("ttl-batch-{i}");
        let fetched = tasks
            .get_task("default", &id, "owner-batch", None)
            .await
            .unwrap();
        assert!(fetched.is_none(), "task {id} must be reaped");
    }

    let again = events.cleanup_expired().await.unwrap();
    assert_eq!(again, 0, "cleanup_expired is idempotent after draining");
}

/// A zero TTL disables expiry: nothing is reaped no matter how old, and
/// `cleanup_expired` returns 0.
///
/// Call with a store configured for `RetentionConfig::DISABLED` (both
/// TTLs zero).
pub async fn test_cleanup_zero_ttl_keeps_everything(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("ttl-zero-1", "ctx-ttl");
    atomic
        .create_task_with_events(
            "default",
            "owner-ttl",
            task,
            vec![make_status_event_for(
                "ttl-zero-1",
                "ctx-ttl",
                "TASK_STATE_SUBMITTED",
            )],
        )
        .await
        .unwrap();

    // Even after the row ages, a zero TTL must not reap it.
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

    let deleted = events.cleanup_expired().await.unwrap();
    assert_eq!(deleted, 0, "zero TTL disables expiry; nothing is reaped");

    let fetched = tasks
        .get_task("default", "ttl-zero-1", "owner-ttl", None)
        .await
        .unwrap();
    assert!(fetched.is_some(), "zero TTL must keep the task");
    let stored = events
        .get_events_after("default", "ttl-zero-1", 0)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1, "zero TTL must keep the event");
}

/// DynamoDB-only contract: `cleanup_expired` returns 0 because expiry is
/// engine-native via the item `ttl` attribute, not application-driven.
/// The task and event remain readable from the application's
/// perspective (DynamoDB local does not enforce TTL deletion).
#[cfg(feature = "dynamodb")]
pub async fn test_cleanup_is_noop_for_engine_native_ttl(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
) {
    let task = make_task("ttl-native-1", "ctx-ttl");
    atomic
        .create_task_with_events(
            "default",
            "owner-ttl",
            task,
            vec![make_status_event_for(
                "ttl-native-1",
                "ctx-ttl",
                "TASK_STATE_SUBMITTED",
            )],
        )
        .await
        .unwrap();

    let deleted = events.cleanup_expired().await.unwrap();
    assert_eq!(
        deleted, 0,
        "engine-native TTL backends do app-level no cleanup; cleanup_expired returns 0"
    );

    let fetched = tasks
        .get_task("default", "ttl-native-1", "owner-ttl", None)
        .await
        .unwrap();
    assert!(
        fetched.is_some(),
        "engine-native cleanup does not delete via the application path"
    );
}

// =========================================================
// A2aPushDeliveryStore parity tests
//
// Executable helpers every backend wires into its own test module.
// The invariants in each docstring are normative for all backends;
// identical assertion code across in-memory, SQLite, PostgreSQL,
// and DynamoDB runs through these functions.
// =========================================================

use crate::push::{
    A2aPushDeliveryStore, AbandonedReason, ClaimStatus, DeliveryErrorClass, DeliveryOutcome,
    GaveUpReason,
};
use crate::storage::A2aStorageError;
use std::time::{Duration, SystemTime};

/// Unique tuple per test + test-nameable tenant, so the same
/// backend instance can host parallel push-parity runs without
/// cross-test contamination. `who` suffix makes debugging easier
/// — the tuple in an error message points to the test that wrote it.
fn push_tuple(who: &str) -> (String, String, u64, String) {
    (
        format!("t-pd-{who}"),
        format!("task-{who}-{}", uuid::Uuid::now_v7()),
        1,
        format!("cfg-{who}"),
    )
}

/// PD-CLAIM-001: first `claim_delivery` on a tuple succeeds and
/// returns `DeliveryClaim { generation: 1, delivery_attempt_count:
/// 0, status: Pending }` with `claimant` and `claimed_at` set from
/// the arguments. `delivery_attempt_count` starts at `0` because no
/// POST has been started yet — claim acquisition does not consume
/// budget. A second `claim_delivery` with the same tuple and a live
/// expiry returns `ClaimAlreadyHeld` without mutating the stored row.
pub async fn test_push_claim_is_exclusive(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-001");
    let expiry = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", expiry)
        .await
        .expect("first claim must succeed");
    assert_eq!(claim.claimant, "A");
    assert_eq!(claim.generation, 1);
    assert_eq!(claim.delivery_attempt_count, 0, "no POST started yet");
    assert_eq!(claim.status, ClaimStatus::Pending);

    let result = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", expiry)
        .await;
    match result {
        Err(A2aStorageError::ClaimAlreadyHeld {
            tenant: et,
            task_id: ett,
            event_sequence: es,
            config_id: ec,
        }) => {
            // `ends_with` accommodates test harnesses that prefix
            // the tenant (e.g., DynamoDB TestStorage) for parallel
            // isolation; bare backends match exactly.
            assert!(
                et.ends_with(&tenant),
                "tenant echo: got {et:?}, expected suffix {tenant:?}"
            );
            assert_eq!(ett, task_id);
            assert_eq!(es, seq);
            assert_eq!(ec, config_id);
        }
        Ok(other) => panic!("expected ClaimAlreadyHeld, got claim {other:?}"),
        Err(other) => panic!("expected ClaimAlreadyHeld, got {other:?}"),
    }
}

/// PD-CLAIM-002: a claim whose `claimed_at + claim_expiry < now`
/// and whose status is `Pending` or `Attempting` is re-claimable.
/// The re-claim returns the new `claimant`, a fresh `claimed_at`,
/// `generation` incremented by 1, `delivery_attempt_count`
/// **unchanged** (claim acquisition does not consume budget —
/// only `record_attempt_started` advances the count), and `status`
/// reset to `Pending`. The prior claimant's row is replaced, not
/// duplicated. The budget-preservation part of this invariant
/// blocks the pathological case where repeated crash-before-POST
/// cycles exhaust `push_max_attempts` without any real POST
/// happening.
pub async fn test_push_claim_expired_is_reclaimable(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-002");
    let short = Duration::from_millis(30);
    let long = Duration::from_secs(60);

    let claim_a = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", short)
        .await
        .expect("A's first claim");
    assert_eq!(claim_a.generation, 1);
    assert_eq!(claim_a.delivery_attempt_count, 0);

    // Wait past A's expiry.
    tokio::time::sleep(Duration::from_millis(80)).await;

    let claim_b = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await
        .expect("B re-claims after A's expiry");
    assert_eq!(claim_b.claimant, "B");
    assert_eq!(claim_b.generation, 2, "generation advances on re-claim");
    assert_eq!(
        claim_b.delivery_attempt_count, 0,
        "re-claim preserves the prior count (budget-preservation invariant)"
    );
    assert_eq!(claim_b.status, ClaimStatus::Pending);
    assert!(
        claim_b.claimed_at >= claim_a.claimed_at,
        "claimed_at refreshed on re-claim"
    );
}

/// PD-CLAIM-002b: fencing — `record_delivery_outcome` with a stale
/// `(claimant, claim_generation)` pair returns
/// `StaleDeliveryClaim` and MUST NOT mutate the stored row. Setup:
/// worker A claims (generation=1). Simulate expiry. Worker B
/// re-claims (generation=2). Worker A — now stale — calls
/// `record_delivery_outcome(Succeeded { .. })` with A's original
/// `(claimant, generation=1)`. Expected: `StaleDeliveryClaim`. A
/// subsequent probe of the stored row via another `claim_delivery`
/// attempt confirms B's claim is intact and A's write did not
/// overwrite it. Regression-guards the fencing invariant — stale
/// claimants cannot overwrite a fresh claimant's terminal state.
pub async fn test_push_outcome_fenced_to_current_claim(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-002b");
    let short = Duration::from_millis(30);
    let long = Duration::from_secs(60);

    let claim_a = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", short)
        .await
        .expect("A claims");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let claim_b = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await
        .expect("B re-claims");
    assert_eq!(claim_b.generation, 2);

    // A — now stale — tries to commit Succeeded with generation=1.
    let err = store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            &claim_a.claimant,
            claim_a.generation,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect_err("stale claimant outcome must be rejected");
    match err {
        A2aStorageError::StaleDeliveryClaim { .. } => {}
        other => panic!("expected StaleDeliveryClaim, got {other:?}"),
    }

    // B can still commit — its identity is current. Probe the row by
    // calling claim_delivery again with B's live expiry; terminal
    // status blocks the re-claim. If A's stale outcome had landed as
    // Succeeded, B's outcome-record below would see a terminal row
    // and the subsequent probe would still block, but then B's state
    // wouldn't match what B wrote. So we assert both (a) B can write
    // Succeeded and (b) the claim is blocked after.
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            &claim_b.claimant,
            claim_b.generation,
            DeliveryOutcome::Succeeded { http_status: 204 },
        )
        .await
        .expect("B's outcome with current identity must succeed");

    let reclaim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "C", "owner-x", long)
        .await;
    assert!(
        matches!(reclaim, Err(A2aStorageError::ClaimAlreadyHeld { .. })),
        "terminal blocks re-claim; got {reclaim:?}"
    );
}

/// PD-CLAIM-003: `record_delivery_outcome(Succeeded { .. })`
/// transitions the claim to status `Succeeded`. Subsequent
/// `claim_delivery` on the same tuple returns `ClaimAlreadyHeld`
/// regardless of how much time has passed beyond the expiry. This
/// is the at-least-once guarantee: once confirmed, never re-posted.
pub async fn test_push_claim_terminal_succeeded_blocks_reclaim(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-003");
    let short = Duration::from_millis(20);
    let long = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", short)
        .await
        .expect("claim");
    store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim.generation)
        .await
        .expect("attempt-started");
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            "A",
            claim.generation,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect("Succeeded commit");

    tokio::time::sleep(Duration::from_millis(80)).await;
    let err = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await;
    assert!(
        matches!(err, Err(A2aStorageError::ClaimAlreadyHeld { .. })),
        "Succeeded claims are never re-claimable regardless of expiry; got {err:?}"
    );
}

/// PD-CLAIM-004: `record_delivery_outcome(GaveUp { .. })`
/// transitions the claim to status `GaveUp` and the tuple is not
/// re-claimable. The row persists so `list_failed_deliveries` can
/// surface it within the retention window.
pub async fn test_push_claim_terminal_gaveup_blocks_reclaim(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-004");
    let short = Duration::from_millis(20);
    let long = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", short)
        .await
        .expect("claim");
    store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim.generation)
        .await
        .expect("attempt-started");
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            "A",
            claim.generation,
            DeliveryOutcome::GaveUp {
                reason: GaveUpReason::MaxAttemptsExhausted,
                last_error_class: DeliveryErrorClass::HttpError5xx { status: 503 },
                last_http_status: Some(503),
                retained_until: SystemTime::now() + Duration::from_secs(3600),
            },
        )
        .await
        .expect("GaveUp commit");

    tokio::time::sleep(Duration::from_millis(80)).await;
    let err = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await;
    assert!(
        matches!(err, Err(A2aStorageError::ClaimAlreadyHeld { .. })),
        "GaveUp claims are never re-claimable; got {err:?}"
    );

    // Visible via list_failed_deliveries.
    let failed = store
        .list_failed_deliveries(&tenant, SystemTime::UNIX_EPOCH, 100)
        .await
        .expect("list");
    assert_eq!(failed.len(), 1, "GaveUp surfaces in failed list");
    assert_eq!(failed[0].task_id, task_id);
    assert_eq!(failed[0].config_id, config_id);
}

/// A failed-delivery record is kept until its `retained_until`, then
/// `cleanup_expired` removes it and counts it. A record still inside
/// its retention survives, and so does a non-terminal claim whose claim
/// expiry has passed — that is a delivery to resume, not a failure
/// record.
///
/// Call with a store whose task and event retention is disabled, so
/// the returned count is failed-delivery records only.
pub async fn test_cleanup_reaps_failed_deliveries_past_retention(
    store: &dyn A2aPushDeliveryStore,
    events: &dyn A2aEventStore,
) {
    let (tenant, expired_task, seq, config_id) = push_tuple("ret-001");
    let kept_task = format!("task-ret-kept-{}", uuid::Uuid::now_v7());
    let stuck_task = format!("task-ret-stuck-{}", uuid::Uuid::now_v7());
    let now = SystemTime::now();

    for (task_id, retained_until) in [
        (&expired_task, now - Duration::from_secs(1)),
        (&kept_task, now + Duration::from_secs(3600)),
    ] {
        let claim = store
            .claim_delivery(
                &tenant,
                task_id,
                seq,
                &config_id,
                "A",
                "owner-x",
                Duration::from_secs(60),
            )
            .await
            .expect("claim");
        store
            .record_delivery_outcome(
                &tenant,
                task_id,
                seq,
                &config_id,
                "A",
                claim.generation,
                DeliveryOutcome::GaveUp {
                    reason: GaveUpReason::MaxAttemptsExhausted,
                    last_error_class: DeliveryErrorClass::HttpError5xx { status: 503 },
                    last_http_status: Some(503),
                    retained_until,
                },
            )
            .await
            .expect("GaveUp commit");
    }
    store
        .claim_delivery(
            &tenant,
            &stuck_task,
            seq,
            &config_id,
            "A",
            "owner-x",
            Duration::from_millis(1),
        )
        .await
        .expect("claim");
    tokio::time::sleep(Duration::from_millis(20)).await;

    let deleted = events.cleanup_expired().await.expect("cleanup");
    assert_eq!(deleted, 1, "only the record past its retention is removed");

    let failed = store
        .list_failed_deliveries(&tenant, SystemTime::UNIX_EPOCH, 100)
        .await
        .expect("list");
    let failed_tasks: Vec<&str> = failed.iter().map(|f| f.task_id.as_str()).collect();
    assert_eq!(failed_tasks, vec![kept_task.as_str()]);

    let reclaimable = store
        .list_reclaimable_claims(100)
        .await
        .expect("reclaimable");
    assert!(
        reclaimable.iter().any(|c| c.task_id == stuck_task),
        "an expired non-terminal claim is not a failed-delivery record"
    );

    assert_eq!(
        events.cleanup_expired().await.expect("cleanup"),
        0,
        "idempotent"
    );
}

/// PD-CLAIM-005: `record_delivery_outcome(Abandoned { .. })`
/// transitions the claim to status `Abandoned` and the tuple is not
/// re-claimable. `list_failed_deliveries` MUST NOT return this row —
/// nothing failed on the delivery side, the surrounding context
/// (config or task) went away.
pub async fn test_push_claim_terminal_abandoned_blocks_reclaim_and_not_listed(
    store: &dyn A2aPushDeliveryStore,
) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-005");
    let short = Duration::from_millis(20);
    let long = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", short)
        .await
        .expect("claim");
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            "A",
            claim.generation,
            DeliveryOutcome::Abandoned {
                reason: AbandonedReason::ConfigDeleted,
            },
        )
        .await
        .expect("Abandoned commit");

    tokio::time::sleep(Duration::from_millis(80)).await;
    let err = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await;
    assert!(
        matches!(err, Err(A2aStorageError::ClaimAlreadyHeld { .. })),
        "Abandoned claims are never re-claimable; got {err:?}"
    );

    // Abandoned MUST NOT appear in failed-delivery list.
    let failed = store
        .list_failed_deliveries(&tenant, SystemTime::UNIX_EPOCH, 100)
        .await
        .expect("list");
    assert!(
        failed.iter().all(|f| f.config_id != config_id),
        "Abandoned must not surface in list_failed_deliveries"
    );
}

/// PD-ATTEMPT-001: `record_attempt_started(claimant, generation)`
/// with the current claim identity advances `delivery_attempt_count`
/// by 1, transitions `status` to `Attempting`, and returns the new
/// count. Repeated calls (two pre-flight starts without an
/// intervening outcome) each advance by 1 — the method is the sole
/// budget-consumer and every call is billed.
pub async fn test_push_attempt_started_advances_count_and_status(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("att-001");
    let long = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", long)
        .await
        .expect("claim");
    assert_eq!(claim.delivery_attempt_count, 0);
    assert_eq!(claim.status, ClaimStatus::Pending);

    let count_1 = store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim.generation)
        .await
        .expect("start 1");
    assert_eq!(count_1, 1, "first start increments count to 1");

    let count_2 = store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim.generation)
        .await
        .expect("start 2");
    assert_eq!(count_2, 2, "second start (pre-retry) increments to 2");

    // Re-claim window long enough — claim still held by A. Probe via
    // claim_delivery with a different claimant: ClaimAlreadyHeld.
    let err = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await;
    assert!(matches!(err, Err(A2aStorageError::ClaimAlreadyHeld { .. })));
}

/// PD-ATTEMPT-002: `record_attempt_started` is fenced identically
/// to `record_delivery_outcome`. A caller whose `(claimant,
/// claim_generation)` does not match the stored claim receives
/// `StaleDeliveryClaim` and the row is NOT mutated
/// (`delivery_attempt_count` stays at its pre-call value). This is
/// what prevents a stalled worker that wakes after re-claim from
/// advancing the budget counter a second time for the same logical
/// attempt.
pub async fn test_push_attempt_started_is_fenced(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("att-002");
    let short = Duration::from_millis(30);
    let long = Duration::from_secs(60);

    let claim_a = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", short)
        .await
        .expect("A claim");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let claim_b = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await
        .expect("B re-claim");
    assert_eq!(claim_b.generation, claim_a.generation + 1);

    // A — stale — tries to start an attempt.
    let err = store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim_a.generation)
        .await
        .expect_err("stale record_attempt_started must fail");
    match err {
        A2aStorageError::StaleDeliveryClaim { .. } => {}
        other => panic!("expected StaleDeliveryClaim, got {other:?}"),
    }

    // B's start advances from the pre-A-stale-call count (which was 0,
    // and stays 0 because A's call was rejected without mutation).
    let count = store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "B", claim_b.generation)
        .await
        .expect("B start");
    assert_eq!(
        count, 1,
        "stale A did not advance the counter; B sees count=1"
    );
}

/// PD-CLAIM-006: `record_delivery_outcome(Retry { .. })` with the
/// current `(claimant, claim_generation)` keeps the claim open
/// (status stays `Attempting`) and updates `last_http_status` +
/// `last_error_class` on the row. `delivery_attempt_count`,
/// `generation`, and `claimant` are unchanged — the attempt was
/// already accounted for by `record_attempt_started` before the
/// POST, and the retry is the same claimant's work. A subsequent
/// `claim_delivery` against the same tuple with the original live
/// expiry still returns `ClaimAlreadyHeld`.
pub async fn test_push_retry_outcome_keeps_claim_open(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-006");
    let long = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", long)
        .await
        .expect("claim");
    let count_1 = store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim.generation)
        .await
        .expect("start 1");
    assert_eq!(count_1, 1);

    let next = SystemTime::now() + Duration::from_secs(2);
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            "A",
            claim.generation,
            DeliveryOutcome::Retry {
                next_attempt_at: next,
                http_status: Some(503),
                error_class: DeliveryErrorClass::HttpError5xx { status: 503 },
            },
        )
        .await
        .expect("Retry outcome");

    // Re-claim by another claimant must still fail (claim open).
    let err = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await;
    assert!(matches!(err, Err(A2aStorageError::ClaimAlreadyHeld { .. })));

    // A's next attempt-start advances to 2 (Retry did not touch the counter).
    let count_2 = store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim.generation)
        .await
        .expect("start 2");
    assert_eq!(count_2, 2, "Retry did not advance the counter");
}

/// PD-CLAIM-007: `record_delivery_outcome` is idempotent against
/// its own terminal state. Calling `Succeeded` twice on the same
/// tuple is a no-op on the second call; the row is unchanged.
/// Same for `GaveUp` and `Abandoned`. This shields worker
/// double-dispatch (e.g., a sentinel + normal path both firing) from
/// corrupting the claim row.
pub async fn test_push_outcome_idempotent_on_terminal(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("cl-007");
    let long = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "A", "owner-x", long)
        .await
        .expect("claim");
    store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "A", claim.generation)
        .await
        .expect("start");
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            "A",
            claim.generation,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect("first Succeeded");

    // Second identical Succeeded call is a no-op.
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            "A",
            claim.generation,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect("second Succeeded must be no-op Ok");

    // Row state unchanged: re-claim still blocked.
    let err = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "B", "owner-x", long)
        .await;
    assert!(matches!(err, Err(A2aStorageError::ClaimAlreadyHeld { .. })));
}

/// PD-SWEEP-001: `sweep_expired_claims` returns the count of
/// claim rows currently satisfying the re-claimability derivation
/// (`claimed_at + claim_expiry < now AND status IN {Pending,
/// Attempting}`). The sweep MUST NOT transition any claim status —
/// re-claimability is derived on `claim_delivery`, not stored.
/// The sweep MUST NOT affect `Succeeded` / `GaveUp` / `Abandoned`
/// rows (they are never counted regardless of age). Backends MAY
/// piggy-back terminal-row retention cleanup on the same call; the
/// test does not assert a specific cleanup policy.
pub async fn test_push_sweep_counts_expired_nonterminal_and_preserves_status(
    store: &dyn A2aPushDeliveryStore,
) {
    let (tenant_a, task_a, seq_a, config_a) = push_tuple("sw-fresh");
    let (tenant_b, task_b, seq_b, config_b) = push_tuple("sw-expired-pending");
    let (tenant_c, task_c, seq_c, config_c) = push_tuple("sw-expired-succeeded");
    let short = Duration::from_millis(30);
    let long = Duration::from_secs(60);

    // A: fresh Pending (not eligible).
    let _ = store
        .claim_delivery(&tenant_a, &task_a, seq_a, &config_a, "w", "owner-x", long)
        .await
        .expect("A claim");

    // B: expired Pending (eligible).
    let _ = store
        .claim_delivery(&tenant_b, &task_b, seq_b, &config_b, "w", "owner-x", short)
        .await
        .expect("B claim");

    // C: terminal (never eligible even after expiry).
    let claim_c = store
        .claim_delivery(&tenant_c, &task_c, seq_c, &config_c, "w", "owner-x", short)
        .await
        .expect("C claim");
    store
        .record_attempt_started(
            &tenant_c,
            &task_c,
            seq_c,
            &config_c,
            "w",
            claim_c.generation,
        )
        .await
        .expect("C start");
    store
        .record_delivery_outcome(
            &tenant_c,
            &task_c,
            seq_c,
            &config_c,
            "w",
            claim_c.generation,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect("C Succeeded");

    tokio::time::sleep(Duration::from_millis(80)).await;
    let eligible = store.sweep_expired_claims().await.expect("sweep");
    assert!(
        eligible >= 1,
        "at least B's expired Pending row is eligible (got {eligible})"
    );

    // Status preservation: A still claimable only by probe via
    // ClaimAlreadyHeld; C still blocks re-claim; B can be re-claimed
    // after expiry — proving B's status is still non-terminal, not
    // rewritten to something sweep-invented.
    assert!(matches!(
        store
            .claim_delivery(
                &tenant_a, &task_a, seq_a, &config_a, "probe", "owner-x", long
            )
            .await,
        Err(A2aStorageError::ClaimAlreadyHeld { .. })
    ));
    let re_b = store
        .claim_delivery(&tenant_b, &task_b, seq_b, &config_b, "w2", "owner-x", long)
        .await
        .expect("B is re-claimable after expiry (status stayed non-terminal)");
    assert_eq!(re_b.generation, 2);
    assert!(matches!(
        store
            .claim_delivery(
                &tenant_c, &task_c, seq_c, &config_c, "probe", "owner-x", long
            )
            .await,
        Err(A2aStorageError::ClaimAlreadyHeld { .. })
    ));
}

/// PD-RECLAIM-001: `list_reclaimable_claims(limit)` returns
/// expired-but-non-terminal rows with tenant/owner/task/sequence/
/// config identifiers, and excludes fresh rows, terminal rows
/// (`Succeeded` / `GaveUp` / `Abandoned`), and rows that have been
/// re-claimed back to a live generation. This is the enumeration
/// the server's reclaim-and-redispatch loop consumes.
pub async fn test_push_list_reclaimable_filters_and_returns_identity(
    store: &dyn A2aPushDeliveryStore,
) {
    let (tenant_a, task_a, seq_a, config_a) = push_tuple("rcl-fresh");
    let (tenant_b, task_b, seq_b, config_b) = push_tuple("rcl-expired");
    let (tenant_c, task_c, seq_c, config_c) = push_tuple("rcl-succeeded");
    let short = Duration::from_millis(30);
    let long = Duration::from_secs(60);

    // A: fresh, non-expired — must NOT appear.
    let _ = store
        .claim_delivery(&tenant_a, &task_a, seq_a, &config_a, "w", "owner-rcl", long)
        .await
        .expect("A claim");

    // B: expired + Pending — MUST appear with owner = "owner-rcl".
    let _ = store
        .claim_delivery(
            &tenant_b,
            &task_b,
            seq_b,
            &config_b,
            "w",
            "owner-rcl",
            short,
        )
        .await
        .expect("B claim");

    // C: expired but terminal Succeeded — must NOT appear (terminal
    // rows never reclaim regardless of age).
    let claim_c = store
        .claim_delivery(
            &tenant_c,
            &task_c,
            seq_c,
            &config_c,
            "w",
            "owner-rcl",
            short,
        )
        .await
        .expect("C claim");
    store
        .record_attempt_started(
            &tenant_c,
            &task_c,
            seq_c,
            &config_c,
            "w",
            claim_c.generation,
        )
        .await
        .expect("C start");
    store
        .record_delivery_outcome(
            &tenant_c,
            &task_c,
            seq_c,
            &config_c,
            "w",
            claim_c.generation,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect("C Succeeded");

    tokio::time::sleep(Duration::from_millis(80)).await;

    let rows = store
        .list_reclaimable_claims(16)
        .await
        .expect("list_reclaimable_claims");

    // B must be in the result; A and C must not.
    let has_a = rows
        .iter()
        .any(|r| r.tenant == tenant_a && r.task_id == task_a && r.config_id == config_a);
    let has_b = rows
        .iter()
        .any(|r| r.tenant == tenant_b && r.task_id == task_b && r.config_id == config_b);
    let has_c = rows
        .iter()
        .any(|r| r.tenant == tenant_c && r.task_id == task_c && r.config_id == config_c);
    assert!(!has_a, "fresh non-expired row must not be reclaimable");
    assert!(has_b, "expired non-terminal row must be reclaimable");
    assert!(!has_c, "terminal row must not be reclaimable");

    // Owner + sequence round-trip for B: the reclaim sweeper uses
    // these to call `A2aTaskStorage::get_task`, so they must match
    // what was passed to `claim_delivery`.
    let row_b = rows
        .into_iter()
        .find(|r| r.task_id == task_b && r.config_id == config_b)
        .expect("B row");
    assert_eq!(row_b.owner, "owner-rcl");
    assert_eq!(row_b.event_sequence, seq_b);
}

/// PD-LIST-001: `list_failed_deliveries(tenant, since, limit)`
/// returns rows with status `GaveUp` only, ordered newest-first
/// (`gave_up_at` descending), filtered by `gave_up_at >= since`,
/// capped at `limit`. Rows with status `Succeeded`, `Abandoned`,
/// `Pending`, `Attempting` are excluded.
pub async fn test_push_list_failed_filters_and_orders(store: &dyn A2aPushDeliveryStore) {
    let tenant = format!("t-pd-list-001-{}", uuid::Uuid::now_v7());
    let long = Duration::from_secs(60);

    // Three GaveUp rows at distinct times, plus one Succeeded and
    // one Abandoned to prove they are filtered out.
    async fn seed_gave_up(
        store: &dyn A2aPushDeliveryStore,
        tenant: &str,
        suffix: &str,
        expiry: Duration,
    ) {
        let task = format!("task-gu-{suffix}");
        let config = format!("cfg-gu-{suffix}");
        let seq = 1u64;
        let claim = store
            .claim_delivery(tenant, &task, seq, &config, "w", "owner-x", expiry)
            .await
            .expect("claim");
        store
            .record_attempt_started(tenant, &task, seq, &config, "w", claim.generation)
            .await
            .expect("start");
        store
            .record_delivery_outcome(
                tenant,
                &task,
                seq,
                &config,
                "w",
                claim.generation,
                DeliveryOutcome::GaveUp {
                    reason: GaveUpReason::MaxAttemptsExhausted,
                    last_error_class: DeliveryErrorClass::HttpError5xx { status: 502 },
                    last_http_status: Some(502),
                    retained_until: SystemTime::now() + Duration::from_secs(3600),
                },
            )
            .await
            .expect("GaveUp");
    }
    seed_gave_up(store, &tenant, "alpha", long).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    seed_gave_up(store, &tenant, "bravo", long).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    seed_gave_up(store, &tenant, "charlie", long).await;

    // Succeeded row.
    {
        let task = "task-ok".to_string();
        let config = "cfg-ok".to_string();
        let claim = store
            .claim_delivery(&tenant, &task, 1, &config, "w", "owner-x", long)
            .await
            .expect("claim ok");
        store
            .record_attempt_started(&tenant, &task, 1, &config, "w", claim.generation)
            .await
            .expect("start ok");
        store
            .record_delivery_outcome(
                &tenant,
                &task,
                1,
                &config,
                "w",
                claim.generation,
                DeliveryOutcome::Succeeded { http_status: 200 },
            )
            .await
            .expect("ok");
    }
    // Abandoned row.
    {
        let task = "task-ab".to_string();
        let config = "cfg-ab".to_string();
        let claim = store
            .claim_delivery(&tenant, &task, 1, &config, "w", "owner-x", long)
            .await
            .expect("claim ab");
        store
            .record_delivery_outcome(
                &tenant,
                &task,
                1,
                &config,
                "w",
                claim.generation,
                DeliveryOutcome::Abandoned {
                    reason: AbandonedReason::TaskDeleted,
                },
            )
            .await
            .expect("ab");
    }

    let all = store
        .list_failed_deliveries(&tenant, SystemTime::UNIX_EPOCH, 100)
        .await
        .expect("list all");
    assert_eq!(all.len(), 3, "only GaveUp rows are listed");

    // Newest-first ordering: charlie > bravo > alpha by gave_up_at.
    assert!(all[0].config_id.ends_with("charlie"));
    assert!(all[1].config_id.ends_with("bravo"));
    assert!(all[2].config_id.ends_with("alpha"));

    // Limit capping.
    let top_two = store
        .list_failed_deliveries(&tenant, SystemTime::UNIX_EPOCH, 2)
        .await
        .expect("list top 2");
    assert_eq!(top_two.len(), 2);
    assert!(top_two[0].config_id.ends_with("charlie"));
    assert!(top_two[1].config_id.ends_with("bravo"));

    // since= filtering: exclude alpha by using a cutoff between
    // alpha's and bravo's gave_up_at. Conservative pick: alpha's
    // gave_up_at + 1ms.
    let cutoff = all[2].gave_up_at + Duration::from_millis(1);
    let newer = store
        .list_failed_deliveries(&tenant, cutoff, 100)
        .await
        .expect("list newer");
    assert!(
        !newer.iter().any(|f| f.config_id.ends_with("alpha")),
        "alpha should be filtered by since cutoff"
    );
    assert!(newer.iter().any(|f| f.config_id.ends_with("bravo")));
    assert!(newer.iter().any(|f| f.config_id.ends_with("charlie")));
}

/// PD-LIST-002: `list_failed_deliveries` is tenant-scoped. Rows in
/// other tenants are not returned even if they satisfy the time +
/// limit filters. Anti-enumeration invariant: identical to
/// task-storage tenant scoping.
pub async fn test_push_list_failed_is_tenant_scoped(store: &dyn A2aPushDeliveryStore) {
    let tenant_a = format!("t-pd-list-002-A-{}", uuid::Uuid::now_v7());
    let tenant_b = format!("t-pd-list-002-B-{}", uuid::Uuid::now_v7());
    let long = Duration::from_secs(60);

    for (tenant, cfg_tag) in [(&tenant_a, "A"), (&tenant_b, "B")] {
        let task = format!("task-{cfg_tag}");
        let config = format!("cfg-{cfg_tag}");
        let claim = store
            .claim_delivery(tenant, &task, 1, &config, "w", "owner-x", long)
            .await
            .expect("claim");
        store
            .record_attempt_started(tenant, &task, 1, &config, "w", claim.generation)
            .await
            .expect("start");
        store
            .record_delivery_outcome(
                tenant,
                &task,
                1,
                &config,
                "w",
                claim.generation,
                DeliveryOutcome::GaveUp {
                    reason: GaveUpReason::MaxAttemptsExhausted,
                    last_error_class: DeliveryErrorClass::Timeout,
                    last_http_status: None,
                    retained_until: SystemTime::now() + Duration::from_secs(3600),
                },
            )
            .await
            .expect("GaveUp");
    }

    let a_rows = store
        .list_failed_deliveries(&tenant_a, SystemTime::UNIX_EPOCH, 100)
        .await
        .expect("list A");
    assert_eq!(a_rows.len(), 1);
    assert_eq!(a_rows[0].config_id, "cfg-A");

    let b_rows = store
        .list_failed_deliveries(&tenant_b, SystemTime::UNIX_EPOCH, 100)
        .await
        .expect("list B");
    assert_eq!(b_rows.len(), 1);
    assert_eq!(b_rows[0].config_id, "cfg-B");
}

/// PD-LIST-003: [`crate::push::FailedDelivery`]'s public fields do
/// not include credentials, tokens, request bodies, or response
/// bodies — enforced by the type itself. The parity test asserts
/// that the diagnostics populated on `GaveUp` round-trip correctly:
/// `last_error_class`, `last_http_status`, `first_attempted_at`,
/// `last_attempted_at`, `gave_up_at`, `delivery_attempt_count`.
/// Regression-guards the invariant that failed-delivery records are
/// secret-free by construction.
pub async fn test_push_failed_delivery_diagnostics_roundtrip(store: &dyn A2aPushDeliveryStore) {
    let (tenant, task_id, seq, config_id) = push_tuple("list-003");
    let long = Duration::from_secs(60);

    let claim = store
        .claim_delivery(&tenant, &task_id, seq, &config_id, "w", "owner-x", long)
        .await
        .expect("claim");
    // Backends store attempt times at micro- or millisecond precision, so
    // a stored time can fall below a nanosecond `before` taken in the same
    // millisecond. Floor the window's start to the millisecond.
    let before = {
        let since_epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        SystemTime::UNIX_EPOCH + Duration::from_millis(since_epoch.as_millis() as u64)
    };
    store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "w", claim.generation)
        .await
        .expect("start 1");
    store
        .record_attempt_started(&tenant, &task_id, seq, &config_id, "w", claim.generation)
        .await
        .expect("start 2");
    store
        .record_delivery_outcome(
            &tenant,
            &task_id,
            seq,
            &config_id,
            "w",
            claim.generation,
            DeliveryOutcome::GaveUp {
                reason: GaveUpReason::MaxAttemptsExhausted,
                last_error_class: DeliveryErrorClass::HttpError5xx { status: 503 },
                last_http_status: Some(503),
                retained_until: SystemTime::now() + Duration::from_secs(3600),
            },
        )
        .await
        .expect("GaveUp");
    let after = SystemTime::now();

    let rows = store
        .list_failed_deliveries(&tenant, SystemTime::UNIX_EPOCH, 10)
        .await
        .expect("list");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.task_id, task_id);
    assert_eq!(row.config_id, config_id);
    assert_eq!(row.event_sequence, seq);
    assert_eq!(row.delivery_attempt_count, 2, "two starts recorded");
    assert_eq!(row.last_http_status, Some(503));
    assert!(matches!(
        row.last_error_class,
        DeliveryErrorClass::HttpError5xx { status: 503 }
    ));
    assert!(
        row.first_attempted_at >= before && row.first_attempted_at <= after,
        "first_attempted_at in window"
    );
    assert!(row.last_attempted_at >= row.first_attempted_at);
    assert!(row.gave_up_at >= row.last_attempted_at);
    assert!(row.gave_up_at <= after);
}

/// PD-FROZEN-001: `record_attempt_started` against a terminal row
/// (same claimant, same generation — the fencing identity still
/// matches) returns `StaleDeliveryClaim` and does NOT mutate the
/// row. Exercised for each of the three terminal variants.
pub async fn test_push_attempt_started_rejected_after_terminal(store: &dyn A2aPushDeliveryStore) {
    let long = Duration::from_secs(60);

    async fn seed_and_commit_terminal(
        store: &dyn A2aPushDeliveryStore,
        suffix: &str,
        seed_outcome: DeliveryOutcome,
    ) -> (String, String, u64, String, String, u64, u32) {
        let (tenant, task_id, seq, config_id) = push_tuple(suffix);
        let claim = store
            .claim_delivery(
                &tenant,
                &task_id,
                seq,
                &config_id,
                "w",
                "owner-x",
                Duration::from_secs(60),
            )
            .await
            .expect("claim");
        // At least one attempt start (so count > 0 for checking).
        let count_before = store
            .record_attempt_started(&tenant, &task_id, seq, &config_id, "w", claim.generation)
            .await
            .expect("start");
        store
            .record_delivery_outcome(
                &tenant,
                &task_id,
                seq,
                &config_id,
                "w",
                claim.generation,
                seed_outcome,
            )
            .await
            .expect("terminal commit");
        (
            tenant,
            task_id,
            seq,
            config_id,
            "w".to_string(),
            claim.generation,
            count_before,
        )
    }

    // Succeeded terminal.
    let (t, tid, seq, cid, claimant, gen_n, count_at_terminal) = seed_and_commit_terminal(
        store,
        "frozen-succ",
        DeliveryOutcome::Succeeded { http_status: 200 },
    )
    .await;
    let err = store
        .record_attempt_started(&t, &tid, seq, &cid, &claimant, gen_n)
        .await
        .expect_err("record_attempt_started on Succeeded row must fail");
    assert!(
        matches!(err, A2aStorageError::StaleDeliveryClaim { .. }),
        "Succeeded-frozen must return StaleDeliveryClaim, got {err:?}"
    );
    // Re-claim is blocked (Succeeded is never re-claimable), so the
    // best we can observe is that the list_failed view remains
    // empty (Succeeded doesn't show there) — which is stable
    // regardless of whether the counter moved. What we really want:
    // re-read the count via the next claim attempt's error. Instead
    // we verify the claim stays terminal by attempting another
    // claim:
    let reclaim = store
        .claim_delivery(&t, &tid, seq, &cid, "other", "owner-x", long)
        .await;
    assert!(matches!(
        reclaim,
        Err(A2aStorageError::ClaimAlreadyHeld { .. })
    ));
    let _ = count_at_terminal;

    // GaveUp terminal.
    let (t, tid, seq, cid, claimant, gen_n, _) = seed_and_commit_terminal(
        store,
        "frozen-gu",
        DeliveryOutcome::GaveUp {
            reason: GaveUpReason::MaxAttemptsExhausted,
            last_error_class: DeliveryErrorClass::HttpError5xx { status: 503 },
            last_http_status: Some(503),
            retained_until: SystemTime::now() + Duration::from_secs(3600),
        },
    )
    .await;
    let err = store
        .record_attempt_started(&t, &tid, seq, &cid, &claimant, gen_n)
        .await
        .expect_err("record_attempt_started on GaveUp row must fail");
    assert!(matches!(err, A2aStorageError::StaleDeliveryClaim { .. }));
    // GaveUp is visible in failed-delivery list; delivery_attempt_count
    // must reflect only attempts from BEFORE the frozen call — i.e.,
    // unchanged by the frozen attempt-start.
    let failed = store
        .list_failed_deliveries(&t, SystemTime::UNIX_EPOCH, 10)
        .await
        .expect("list");
    let row = failed
        .iter()
        .find(|f| f.task_id == tid && f.config_id == cid)
        .expect("GaveUp row present");
    assert_eq!(
        row.delivery_attempt_count, 1,
        "frozen attempt-start must not advance the counter past its pre-call value"
    );

    // Abandoned terminal.
    let (t, tid, seq, cid, claimant, gen_n, _) = seed_and_commit_terminal(
        store,
        "frozen-ab",
        DeliveryOutcome::Abandoned {
            reason: AbandonedReason::ConfigDeleted,
        },
    )
    .await;
    let err = store
        .record_attempt_started(&t, &tid, seq, &cid, &claimant, gen_n)
        .await
        .expect_err("record_attempt_started on Abandoned row must fail");
    assert!(matches!(err, A2aStorageError::StaleDeliveryClaim { .. }));
}

/// PD-FROZEN-002: `record_delivery_outcome` does NOT mutate a
/// terminal row, regardless of the incoming outcome. Covers all
/// four cross-over cases:
/// - Succeeded -> Retry: row stays Succeeded.
/// - Succeeded -> GaveUp: row stays Succeeded (NOT listed as failed).
/// - GaveUp -> Succeeded: row stays GaveUp (listed as failed).
/// - Abandoned -> Succeeded: row stays Abandoned (NOT listed).
pub async fn test_push_outcome_does_not_overwrite_terminal(store: &dyn A2aPushDeliveryStore) {
    let long = Duration::from_secs(60);

    async fn seed_terminal(
        store: &dyn A2aPushDeliveryStore,
        suffix: &str,
        terminal: DeliveryOutcome,
    ) -> (String, String, u64, String, u64) {
        let (tenant, task_id, seq, config_id) = push_tuple(suffix);
        let claim = store
            .claim_delivery(
                &tenant,
                &task_id,
                seq,
                &config_id,
                "w",
                "owner-x",
                Duration::from_secs(60),
            )
            .await
            .expect("claim");
        store
            .record_attempt_started(&tenant, &task_id, seq, &config_id, "w", claim.generation)
            .await
            .expect("start");
        store
            .record_delivery_outcome(
                &tenant,
                &task_id,
                seq,
                &config_id,
                "w",
                claim.generation,
                terminal,
            )
            .await
            .expect("terminal commit");
        (tenant, task_id, seq, config_id, claim.generation)
    }

    // (1) Succeeded -> Retry: no-op, row still Succeeded (blocks re-claim).
    let (t, tid, seq, cid, gen_n) = seed_terminal(
        store,
        "cross-succ-retry",
        DeliveryOutcome::Succeeded { http_status: 201 },
    )
    .await;
    store
        .record_delivery_outcome(
            &t,
            &tid,
            seq,
            &cid,
            "w",
            gen_n,
            DeliveryOutcome::Retry {
                next_attempt_at: SystemTime::now() + Duration::from_secs(1),
                http_status: Some(503),
                error_class: DeliveryErrorClass::HttpError5xx { status: 503 },
            },
        )
        .await
        .expect("Succeeded->Retry must be Ok no-op");
    let rc = store
        .claim_delivery(&t, &tid, seq, &cid, "x", "owner-x", long)
        .await;
    assert!(
        matches!(rc, Err(A2aStorageError::ClaimAlreadyHeld { .. })),
        "row must still be Succeeded; got {rc:?}"
    );
    // Not surfaced as failed.
    let f = store
        .list_failed_deliveries(&t, SystemTime::UNIX_EPOCH, 10)
        .await
        .expect("list");
    assert!(
        !f.iter()
            .any(|row| row.task_id == tid && row.config_id == cid)
    );

    // (2) Succeeded -> GaveUp: no-op, row still Succeeded, NOT in failed list.
    let (t, tid, seq, cid, gen_n) = seed_terminal(
        store,
        "cross-succ-gu",
        DeliveryOutcome::Succeeded { http_status: 200 },
    )
    .await;
    store
        .record_delivery_outcome(
            &t,
            &tid,
            seq,
            &cid,
            "w",
            gen_n,
            DeliveryOutcome::GaveUp {
                reason: GaveUpReason::MaxAttemptsExhausted,
                last_error_class: DeliveryErrorClass::Timeout,
                last_http_status: None,
                retained_until: SystemTime::now() + Duration::from_secs(3600),
            },
        )
        .await
        .expect("Succeeded->GaveUp must be Ok no-op");
    let f = store
        .list_failed_deliveries(&t, SystemTime::UNIX_EPOCH, 10)
        .await
        .expect("list");
    assert!(
        !f.iter()
            .any(|row| row.task_id == tid && row.config_id == cid),
        "Succeeded row must not appear in failed-delivery list"
    );

    // (3) GaveUp -> Succeeded: no-op, row still GaveUp, STILL in failed list.
    let (t, tid, seq, cid, gen_n) = seed_terminal(
        store,
        "cross-gu-succ",
        DeliveryOutcome::GaveUp {
            reason: GaveUpReason::MaxAttemptsExhausted,
            last_error_class: DeliveryErrorClass::HttpError5xx { status: 502 },
            last_http_status: Some(502),
            retained_until: SystemTime::now() + Duration::from_secs(3600),
        },
    )
    .await;
    store
        .record_delivery_outcome(
            &t,
            &tid,
            seq,
            &cid,
            "w",
            gen_n,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect("GaveUp->Succeeded must be Ok no-op");
    let f = store
        .list_failed_deliveries(&t, SystemTime::UNIX_EPOCH, 10)
        .await
        .expect("list");
    assert!(
        f.iter()
            .any(|row| row.task_id == tid && row.config_id == cid),
        "GaveUp row must remain in failed-delivery list after cross-over attempt"
    );

    // (4) Abandoned -> Succeeded: no-op, row still Abandoned.
    let (t, tid, seq, cid, gen_n) = seed_terminal(
        store,
        "cross-ab-succ",
        DeliveryOutcome::Abandoned {
            reason: AbandonedReason::TaskDeleted,
        },
    )
    .await;
    store
        .record_delivery_outcome(
            &t,
            &tid,
            seq,
            &cid,
            "w",
            gen_n,
            DeliveryOutcome::Succeeded { http_status: 200 },
        )
        .await
        .expect("Abandoned->Succeeded must be Ok no-op");
    let rc = store
        .claim_delivery(&t, &tid, seq, &cid, "x", "owner-x", long)
        .await;
    assert!(
        matches!(rc, Err(A2aStorageError::ClaimAlreadyHeld { .. })),
        "row must remain Abandoned (non-re-claimable)"
    );
    let f = store
        .list_failed_deliveries(&t, SystemTime::UNIX_EPOCH, 10)
        .await
        .expect("list");
    assert!(
        !f.iter()
            .any(|row| row.task_id == tid && row.config_id == cid),
        "Abandoned row must not appear in failed-delivery list"
    );
}

/// PD-RACE-001: under concurrent fresh claims from two workers on
/// the same tuple, exactly one call returns `Ok(DeliveryClaim)` and
/// the other returns `ClaimAlreadyHeld`. Primary-key race paths in
/// SQL backends must map to `ClaimAlreadyHeld`, not surface raw
/// unique-violation errors.
pub async fn test_push_concurrent_claim_race<S>(store: std::sync::Arc<S>)
where
    S: A2aPushDeliveryStore + ?Sized + Send + Sync + 'static,
{
    let (tenant, task_id, seq, config_id) = push_tuple("race");
    let long = Duration::from_secs(60);
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

    let mut handles = Vec::new();
    for claimant in ["A", "B"] {
        let store = store.clone();
        let tenant = tenant.clone();
        let task_id = task_id.clone();
        let config_id = config_id.clone();
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            store
                .claim_delivery(
                    &tenant, &task_id, seq, &config_id, claimant, "owner-x", long,
                )
                .await
        }));
    }

    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.expect("task panic"));
    }

    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let held_count = results
        .iter()
        .filter(|r| matches!(r, Err(A2aStorageError::ClaimAlreadyHeld { .. })))
        .count();
    assert_eq!(ok_count, 1, "exactly one winner; got {results:?}");
    assert_eq!(
        held_count, 1,
        "loser must see ClaimAlreadyHeld (not a raw DB error); got {results:?}"
    );
}

// =========================================================
// Atomic pending-dispatch marker parity
//
// When the atomic store opts into `push_dispatch_enabled`, a
// terminal `StatusUpdate` commit MUST also insert a row into
// `a2a_push_pending_dispatches` in the same native transaction;
// non-terminal status commits and artifact-only commits MUST NOT.
// =========================================================

/// A terminal `StatusUpdate` commit writes a marker row in the same
/// transaction.
pub async fn test_atomic_marker_written_for_terminal_status(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    delivery: &dyn A2aPushDeliveryStore,
    push: &dyn A2aPushNotificationStorage,
) {
    assert!(
        atomic.push_dispatch_enabled(),
        "PDM parity test requires an atomic store that has opted in \
         via with_push_dispatch_enabled(true)"
    );

    // Seed Working so the terminal transition is valid.
    let task =
        Task::new("pdm-001", TaskStatus::new(TaskState::Working)).with_context_id("ctx-pdm-001");
    tasks
        .create_task("default", "owner-1", task)
        .await
        .expect("seed task");

    // Pending-dispatch optimization: a push config MUST be registered
    // for the marker to be written. Without a registered config the
    // framework skips the marker write — a config registered after
    // terminal is not eligible for that terminal event anyway, so
    // skipping is correctness-neutral.
    let config = turul_a2a_proto::TaskPushNotificationConfig {
        tenant: "default".into(),
        id: "cfg-pdm-001".into(),
        task_id: "pdm-001".into(),
        url: "https://webhook.example.test/pdm".into(),
        ..Default::default()
    };
    push.create_config("default", config)
        .await
        .expect("register push config");

    let terminal = make_status_event_for("pdm-001", "ctx-pdm-001", "TASK_STATE_COMPLETED");
    let (_task, seqs) = atomic
        .update_task_status_with_events(
            "default",
            "pdm-001",
            "owner-1",
            TaskStatus::new(TaskState::Completed),
            vec![terminal],
        )
        .await
        .expect("terminal atomic commit");
    assert_eq!(seqs.len(), 1);

    let pending = delivery
        .list_stale_pending_dispatches(SystemTime::now() + Duration::from_secs(60), 16)
        .await
        .expect("list markers");
    let hit = pending
        .iter()
        .find(|p| p.task_id == "pdm-001" && p.event_sequence == seqs[0]);
    assert!(
        hit.is_some(),
        "terminal commit must produce a pending-dispatch marker; got {pending:?}"
    );
}

/// PDM-002: a non-terminal `StatusUpdate` commit does NOT produce
/// a marker row.
pub async fn test_atomic_marker_skipped_for_non_terminal_status(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    delivery: &dyn A2aPushDeliveryStore,
) {
    assert!(atomic.push_dispatch_enabled());

    let task =
        Task::new("pdm-002", TaskStatus::new(TaskState::Submitted)).with_context_id("ctx-pdm-002");
    tasks
        .create_task("default", "owner-1", task)
        .await
        .expect("seed task");

    let working = make_status_event_for("pdm-002", "ctx-pdm-002", "TASK_STATE_WORKING");
    atomic
        .update_task_status_with_events(
            "default",
            "pdm-002",
            "owner-1",
            TaskStatus::new(TaskState::Working),
            vec![working],
        )
        .await
        .expect("non-terminal commit");

    let pending = delivery
        .list_stale_pending_dispatches(SystemTime::now() + Duration::from_secs(60), 64)
        .await
        .expect("list markers");
    assert!(
        pending.iter().all(|p| p.task_id != "pdm-002"),
        "non-terminal commit must NOT write a marker; got {pending:?}"
    );
}

/// PDM-003: an `ArtifactUpdate` event (even if the task is terminal
/// at the time of commit — e.g. an emit_artifact against a Working
/// task) does NOT produce a marker row.
pub async fn test_atomic_marker_skipped_for_artifact_event(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    events: &dyn A2aEventStore,
    delivery: &dyn A2aPushDeliveryStore,
) {
    assert!(atomic.push_dispatch_enabled());

    let task =
        Task::new("pdm-003", TaskStatus::new(TaskState::Working)).with_context_id("ctx-pdm-003");
    tasks
        .create_task("default", "owner-1", task.clone())
        .await
        .expect("seed task");

    // Update the task with an artifact-only event — no status change.
    let artifact_event = StreamEvent::ArtifactUpdate {
        artifact_update: crate::streaming::ArtifactUpdatePayload {
            task_id: "pdm-003".into(),
            context_id: "ctx-pdm-003".into(),
            artifact: serde_json::json!({"id": "a-1", "parts": []}),
            append: false,
            last_chunk: true,
        },
    };
    let mut mutated = task.clone();
    mutated.push_text_artifact("a-1", "r", "hello");
    atomic
        .update_task_with_events("default", "owner-1", mutated, vec![artifact_event])
        .await
        .expect("artifact commit");

    // Ensure the event landed.
    let stored = events
        .get_events_after("default", "pdm-003", 0)
        .await
        .expect("events");
    assert!(!stored.is_empty(), "artifact event must be appended");

    let pending = delivery
        .list_stale_pending_dispatches(SystemTime::now() + Duration::from_secs(60), 64)
        .await
        .expect("list markers");
    assert!(
        pending.iter().all(|p| p.task_id != "pdm-003"),
        "artifact-only commit must NOT write a marker; got {pending:?}"
    );
}

/// PDM-004: with the opt-in OFF, a terminal commit does NOT
/// produce a marker row (existing non-push deployments remain
/// untouched). Backend test modules call this with a SEPARATE
/// storage instance that does NOT enable `push_dispatch_enabled`.
pub async fn test_atomic_marker_absent_when_opt_in_off(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    delivery: &dyn A2aPushDeliveryStore,
) {
    assert!(
        !atomic.push_dispatch_enabled(),
        "PDM-004 expects an atomic store with push_dispatch_enabled() == false"
    );

    let task =
        Task::new("pdm-004", TaskStatus::new(TaskState::Working)).with_context_id("ctx-pdm-004");
    tasks
        .create_task("default", "owner-1", task)
        .await
        .expect("seed task");

    let terminal = make_status_event_for("pdm-004", "ctx-pdm-004", "TASK_STATE_COMPLETED");
    atomic
        .update_task_status_with_events(
            "default",
            "pdm-004",
            "owner-1",
            TaskStatus::new(TaskState::Completed),
            vec![terminal],
        )
        .await
        .expect("terminal commit");

    let pending = delivery
        .list_stale_pending_dispatches(SystemTime::now() + Duration::from_secs(60), 64)
        .await
        .expect("list markers");
    assert!(
        pending.iter().all(|p| p.task_id != "pdm-004"),
        "opt-in OFF: no marker expected; got {pending:?}"
    );
}

// =========================================================
// Causal eligibility parity
//
// `list_configs_eligible_at_event(seq)` filters configs whose
// `registered_after_event_sequence < seq`. STRICT less-than:
// a config registered AT seq N is not eligible for event seq N.
// =========================================================

/// Commit two non-terminal events, register config C1, commit
/// terminal event (seq=3), register config C2.
/// `list_configs_eligible_at_event(3)` returns C1 only.
pub async fn test_config_registered_at_or_after_event_not_eligible(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    push: &dyn A2aPushNotificationStorage,
) {
    let tenant = "t-pef-001";
    let task_id = "task-pef-001";
    let owner = "owner-1";

    // Seed Working so the terminal transition is valid.
    let task =
        Task::new(task_id, TaskStatus::new(TaskState::Working)).with_context_id("ctx-pef-001");
    tasks
        .create_task(tenant, owner, task.clone())
        .await
        .expect("seed task");

    // Commit two artifact events via `update_task_with_events` —
    // this bumps `latest_event_sequence` to 2 without altering the
    // state machine. Artifact events exercise the same unconditional
    // latest_event_sequence maintenance that backend parity requires.
    let artifact_evt = |n: u32| StreamEvent::ArtifactUpdate {
        artifact_update: crate::streaming::ArtifactUpdatePayload {
            task_id: task_id.into(),
            context_id: "ctx-pef-001".into(),
            artifact: serde_json::json!({"id": format!("a-{n}"), "parts": []}),
            append: false,
            last_chunk: true,
        },
    };
    atomic
        .update_task_with_events(tenant, owner, task.clone(), vec![artifact_evt(1)])
        .await
        .expect("commit 1");
    atomic
        .update_task_with_events(tenant, owner, task.clone(), vec![artifact_evt(2)])
        .await
        .expect("commit 2");

    // Register C1 — CAS reads latest_event_sequence = 2, stamps C1 with
    // registered_after_event_sequence = 2.
    push.create_config(
        tenant,
        turul_a2a_proto::TaskPushNotificationConfig {
            tenant: tenant.into(),
            id: "cfg-pef-c1".into(),
            task_id: task_id.into(),
            url: "https://example.invalid/c1".into(),
            token: String::new(),
            authentication: None,
        },
    )
    .await
    .expect("register C1");

    // Commit terminal event → sequence 3.
    let completed_status = TaskStatus::new(TaskState::Completed);
    let terminal = make_status_event_for(task_id, "ctx-pef-001", "TASK_STATE_COMPLETED");
    let (_t, seqs) = atomic
        .update_task_status_with_events(tenant, task_id, owner, completed_status, vec![terminal])
        .await
        .expect("terminal commit");
    let terminal_seq = seqs[0];
    assert_eq!(
        terminal_seq, 3,
        "expected seq 3 after two working + one terminal"
    );

    // Register C2 AFTER the terminal commit. CAS reads
    // latest_event_sequence = 3, stamps C2 with seq=3.
    push.create_config(
        tenant,
        turul_a2a_proto::TaskPushNotificationConfig {
            tenant: tenant.into(),
            id: "cfg-pef-c2".into(),
            task_id: task_id.into(),
            url: "https://example.invalid/c2".into(),
            token: String::new(),
            authentication: None,
        },
    )
    .await
    .expect("register C2");

    // Eligibility for terminal seq 3: C1 (2 < 3 true), C2 (3 < 3 false).
    let eligible = push
        .list_configs_eligible_at_event(tenant, task_id, terminal_seq, None, Some(100))
        .await
        .expect("list eligible");
    let ids: Vec<_> = eligible.configs.iter().map(|c| c.id.clone()).collect();
    assert!(
        ids.iter().any(|i| i == "cfg-pef-c1"),
        "C1 must be eligible for seq 3 (registered at seq 2); got {ids:?}"
    );
    assert!(
        !ids.iter().any(|i| i == "cfg-pef-c2"),
        "C2 must NOT be eligible for seq 3 (registered at seq 3); got {ids:?}"
    );

    // And for completeness: `list_configs` (unfiltered) includes both.
    let all = push
        .list_configs(tenant, task_id, None, Some(100))
        .await
        .expect("list all");
    let all_ids: Vec<_> = all.configs.iter().map(|c| c.id.clone()).collect();
    assert!(
        all_ids.iter().any(|i| i == "cfg-pef-c1") && all_ids.iter().any(|i| i == "cfg-pef-c2"),
        "list_configs must still return both configs; got {all_ids:?}"
    );
}

/// Sequential half of the late-registration eligibility property: a
/// `create_config` call that runs AFTER a terminal commit sees the
/// advanced `latest_event_sequence` and stamps its config accordingly
/// — so the stamped config is excluded from fan-out for the event that
/// advanced the floor.
///
/// NOTE: this test covers only the simple sequential ordering and
/// does NOT exercise the interleaving race between `create_config`'s
/// CAS read and CAS write. The in-memory backend pins it with
/// `no_commit_lands_while_a_config_is_being_stamped`. For SQL and
/// DynamoDB, the CAS race is protected by their native transaction
/// mechanisms — SQLite's conditional UPDATE detection, PostgreSQL's
/// SERIALIZABLE isolation with SQLSTATE 40001 retry, DynamoDB's
/// TransactWriteItems `ConditionCheck` on `latestEventSequence` —
/// and is exercised under live-backend stress but not pinned with
/// a parity-level deterministic test.
pub async fn test_late_create_config_stamps_advanced_sequence(
    atomic: &dyn A2aAtomicStore,
    tasks: &dyn A2aTaskStorage,
    push: &dyn A2aPushNotificationStorage,
) {
    let tenant = "t-pef-002";
    let task_id = "task-pef-002";
    let owner = "owner-1";

    let task =
        Task::new(task_id, TaskStatus::new(TaskState::Working)).with_context_id("ctx-pef-002");
    tasks
        .create_task(tenant, owner, task.clone())
        .await
        .expect("seed task");

    // Bump latest_event_sequence to 5 via artifact-only commits —
    // avoids the state-machine constraint on repeated Working→Working
    // transitions while still exercising the unconditional
    // latest_event_sequence maintenance.
    for i in 0..5 {
        let evt = StreamEvent::ArtifactUpdate {
            artifact_update: crate::streaming::ArtifactUpdatePayload {
                task_id: task_id.into(),
                context_id: "ctx-pef-002".into(),
                artifact: serde_json::json!({"id": format!("a-{i}"), "parts": []}),
                append: false,
                last_chunk: true,
            },
        };
        atomic
            .update_task_with_events(tenant, owner, task.clone(), vec![evt])
            .await
            .expect("working commit");
    }

    // Commit terminal → seq 6.
    let terminal = make_status_event_for(task_id, "ctx-pef-002", "TASK_STATE_COMPLETED");
    let (_t, seqs) = atomic
        .update_task_status_with_events(
            tenant,
            task_id,
            owner,
            TaskStatus::new(TaskState::Completed),
            vec![terminal],
        )
        .await
        .expect("terminal commit");
    let terminal_seq = seqs[0];
    assert_eq!(terminal_seq, 6);

    // Register config AFTER the terminal commit. Floor is read at
    // 6, so this config is excluded from fan-out of seq 6.
    push.create_config(
        tenant,
        turul_a2a_proto::TaskPushNotificationConfig {
            tenant: tenant.into(),
            id: "cfg-pef-late".into(),
            task_id: task_id.into(),
            url: "https://example.invalid/late".into(),
            token: String::new(),
            authentication: None,
        },
    )
    .await
    .expect("register late config");

    let eligible = push
        .list_configs_eligible_at_event(tenant, task_id, terminal_seq, None, Some(100))
        .await
        .expect("list eligible");
    assert!(
        eligible.configs.is_empty(),
        "late config must not be eligible for the terminal event; got {:?}",
        eligible.configs.iter().map(|c| &c.id).collect::<Vec<_>>()
    );
}

// =========================================================
// Artifact storage separation contract scenarios.
// These assert observable behavior only: backends are free to
// store artifact bodies inline (in-memory) or as separate
// records (SQLite, PostgreSQL, DynamoDB); reads must be
// indistinguishable either way.
// =========================================================

fn artifact_text(artifact: &turul_a2a_proto::Artifact, part_idx: usize) -> &str {
    match artifact.parts[part_idx].content.as_ref().unwrap() {
        turul_a2a_proto::part::Content::Text(t) => t,
        other => panic!("expected text part, got {other:?}"),
    }
}

/// Large artifact + multiple status transitions: the artifact must
/// survive every transition byte-identically and the task record
/// rewrite cost must not depend on it (asserted per-backend; here we
/// pin the observable contract).
pub async fn test_artifact_separation_roundtrip(storage: &dyn A2aTaskStorage) {
    let big = "x".repeat(64 * 1024);
    storage
        .create_task("default", "owner", make_task("sep-1", "ctx-sep"))
        .await
        .unwrap();
    storage
        .append_artifact(
            "default",
            "sep-1",
            "owner",
            make_artifact("art-big", &big),
            false,
            false,
        )
        .await
        .unwrap();

    for state in [TaskState::Working, TaskState::Completed] {
        storage
            .update_task_status("default", "sep-1", "owner", TaskStatus::new(state))
            .await
            .unwrap();
    }

    let task = storage
        .get_task("default", "sep-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        task.status().unwrap().state().unwrap(),
        TaskState::Completed
    );
    assert_eq!(task.artifacts().len(), 1);
    assert_eq!(task.artifacts()[0].artifact_id, "art-big");
    assert_eq!(artifact_text(&task.artifacts()[0], 0), big);
}

/// Chunked artifact assembled via append=true stays intact across a
/// status transition.
pub async fn test_artifact_chunks_survive_status_transition(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner", make_task("sep-chunk-1", "ctx"))
        .await
        .unwrap();
    storage
        .append_artifact(
            "default",
            "sep-chunk-1",
            "owner",
            make_artifact("art-1", "chunk-1"),
            false,
            false,
        )
        .await
        .unwrap();
    storage
        .append_artifact(
            "default",
            "sep-chunk-1",
            "owner",
            make_artifact("art-1", "chunk-2"),
            true,
            true,
        )
        .await
        .unwrap();

    storage
        .update_task_status(
            "default",
            "sep-chunk-1",
            "owner",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();

    let task = storage
        .get_task("default", "sep-chunk-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.artifacts().len(), 1);
    assert_eq!(task.artifacts()[0].parts.len(), 2);
    assert_eq!(artifact_text(&task.artifacts()[0], 0), "chunk-1");
    assert_eq!(artifact_text(&task.artifacts()[0], 1), "chunk-2");
}

/// Full-task write with a smaller artifact set removes the absent
/// artifact (replace semantics).
pub async fn test_artifact_removal_via_full_task_write(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner", make_task("sep-rm-1", "ctx"))
        .await
        .unwrap();
    for (id, text) in [("art-1", "keep"), ("art-2", "drop")] {
        storage
            .append_artifact(
                "default",
                "sep-rm-1",
                "owner",
                make_artifact(id, text),
                false,
                false,
            )
            .await
            .unwrap();
    }

    let task = storage
        .get_task("default", "sep-rm-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    let mut proto = task.into_proto();
    proto.artifacts.retain(|a| a.artifact_id == "art-1");
    let updated = Task::try_from(proto).unwrap();
    storage
        .update_task("default", "owner", updated)
        .await
        .unwrap();

    let task = storage
        .get_task("default", "sep-rm-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.artifacts().len(), 1);
    assert_eq!(task.artifacts()[0].artifact_id, "art-1");
}

fn status_time(task: &Task) -> chrono::DateTime<chrono::Utc> {
    let ts = task
        .as_proto()
        .status
        .as_ref()
        .and_then(|s| s.timestamp.as_ref())
        .unwrap_or_else(|| panic!("task {} has no status timestamp", task.id()));
    chrono::DateTime::from_timestamp(ts.seconds, ts.nanos as u32).unwrap()
}

/// A submitted task whose status already carries a timestamp
/// `offset_secs` after a fixed past instant. Storage keeps an existing
/// status timestamp, so ordering tests fix the order themselves instead of
/// relying on wall-clock gaps between writes (which can tie).
fn make_task_at(task_id: &str, context_id: &str, offset_secs: i64) -> Task {
    let mut task = make_task(task_id, context_id);
    task.as_proto_mut().status.as_mut().unwrap().timestamp = Some(turul_a2a_proto::Timestamp {
        seconds: 1_600_000_000 + offset_secs,
        nanos: 0,
    });
    task
}

async fn listed_ids(storage: &dyn A2aTaskStorage, filter: TaskFilter) -> Vec<String> {
    storage
        .list_tasks(filter)
        .await
        .unwrap()
        .tasks
        .iter()
        .map(|t| t.id().to_string())
        .collect()
}

/// A2A v1.0.1 §3.1.4: ListTasks is sorted by status timestamp, most
/// recent first. Every status write records a timestamp; artifact and
/// history writes leave it — and the task's position — unchanged.
///
/// The older task has the lexically greater id, so an id tie-break
/// cannot produce the expected order by accident.
pub async fn test_list_orders_by_status_timestamp(storage: &dyn A2aTaskStorage) {
    let older = storage
        .create_task("default", "owner-lo", make_task_at("lo-z", "ctx-lo", 0))
        .await
        .unwrap();
    let newer = storage
        .create_task("default", "owner-lo", make_task_at("lo-a", "ctx-lo", 1))
        .await
        .unwrap();
    assert!(status_time(&older) < status_time(&newer));

    let filter = TaskFilter {
        tenant: Some("default".into()),
        owner: Some("owner-lo".into()),
        context_id: Some("ctx-lo".into()),
        ..Default::default()
    };
    assert_eq!(listed_ids(storage, filter.clone()).await, ["lo-a", "lo-z"]);

    // Artifact, history and full-task writes that keep the status do not
    // reorder.
    storage
        .append_artifact(
            "default",
            "lo-z",
            "owner-lo",
            make_artifact("art-1", "chunk"),
            false,
            false,
        )
        .await
        .unwrap();
    storage
        .append_message("default", "lo-z", "owner-lo", make_message("m-1", "hi"))
        .await
        .unwrap();
    let mut read_back = storage
        .get_task("default", "lo-z", "owner-lo", None)
        .await
        .unwrap()
        .unwrap();
    read_back.append_artifact(make_artifact("art-2", "whole-task write"));
    storage
        .update_task("default", "owner-lo", read_back)
        .await
        .unwrap();
    let unchanged = storage
        .get_task("default", "lo-z", "owner-lo", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status_time(&unchanged), status_time(&older));
    assert_eq!(
        listed_ids(storage, filter.clone()).await,
        ["lo-a", "lo-z"],
        "artifact/history writes must not move a task"
    );

    // A status write moves it to the top.
    let moved = storage
        .update_task_status(
            "default",
            "lo-z",
            "owner-lo",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();
    assert!(status_time(&moved) > status_time(&newer));
    let page = storage.list_tasks(filter).await.unwrap();
    let ids: Vec<&str> = page.tasks.iter().map(|t| t.id()).collect();
    assert_eq!(ids, ["lo-z", "lo-a"]);
    assert!(status_time(&page.tasks[0]) > status_time(&page.tasks[1]));
}

/// `ListTasksRequest.status_timestamp_after`: only tasks whose status
/// timestamp is greater than or equal to the bound.
pub async fn test_list_status_timestamp_after(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner-sa", make_task_at("sa-1", "ctx-sa", 0))
        .await
        .unwrap();
    let second = storage
        .create_task("default", "owner-sa", make_task_at("sa-2", "ctx-sa", 1))
        .await
        .unwrap();
    let bound = status_time(&second);
    let first = storage
        .get_task("default", "sa-1", "owner-sa", None)
        .await
        .unwrap()
        .unwrap();
    assert!(status_time(&first) < bound);

    let after = |at: chrono::DateTime<chrono::Utc>| TaskFilter {
        tenant: Some("default".into()),
        owner: Some("owner-sa".into()),
        status_timestamp_after: Some(at),
        page_size: Some(1),
        ..Default::default()
    };

    let page = storage.list_tasks(after(bound)).await.unwrap();
    let ids: Vec<&str> = page.tasks.iter().map(|t| t.id()).collect();
    assert_eq!(ids, ["sa-2"], "the bound is inclusive");
    assert_eq!(page.total_size, 1, "total_size counts only matching tasks");
    assert!(page.next_page_token.is_empty());

    storage
        .update_task_status(
            "default",
            "sa-1",
            "owner-sa",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();
    let pages = collect_task_pages(storage, after(bound), 2).await;
    assert_eq!(pages, pages_of(&["sa-1", "sa-2"], 1));

    let page = storage
        .list_tasks(after(chrono::Utc::now() + chrono::Duration::days(1)))
        .await
        .unwrap();
    assert!(page.tasks.is_empty());
    assert_eq!(page.total_size, 0);
    assert!(page.next_page_token.is_empty());
}

/// Both branches of `TaskFilter.include_artifacts`: true rehydrates
/// full bodies, false (and unset, the default) trims them.
pub async fn test_list_include_artifacts_branches(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner-ia", make_task("ia-1", "ctx-ia"))
        .await
        .unwrap();
    storage
        .append_artifact(
            "default",
            "ia-1",
            "owner-ia",
            make_artifact("art-1", "body"),
            false,
            false,
        )
        .await
        .unwrap();

    let base = TaskFilter {
        tenant: Some("default".into()),
        owner: Some("owner-ia".into()),
        context_id: Some("ctx-ia".into()),
        ..Default::default()
    };

    let with = storage
        .list_tasks(TaskFilter {
            include_artifacts: Some(true),
            ..base.clone()
        })
        .await
        .unwrap();
    assert_eq!(with.tasks.len(), 1);
    assert_eq!(with.tasks[0].artifacts().len(), 1);
    assert_eq!(artifact_text(&with.tasks[0].artifacts()[0], 0), "body");

    let without = storage
        .list_tasks(TaskFilter {
            include_artifacts: Some(false),
            ..base.clone()
        })
        .await
        .unwrap();
    assert!(without.tasks[0].artifacts().is_empty());

    let default = storage.list_tasks(base).await.unwrap();
    assert!(default.tasks[0].artifacts().is_empty());
}

/// A task created with artifacts already present reads back
/// identically, before and after a status transition.
pub async fn test_create_task_with_artifacts(storage: &dyn A2aTaskStorage) {
    let mut task = make_task("sep-create-1", "ctx");
    task.push_text_artifact("art-born", "Result", "born with task");
    storage.create_task("default", "owner", task).await.unwrap();

    let fetched = storage
        .get_task("default", "sep-create-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.artifacts().len(), 1);
    assert_eq!(fetched.artifacts()[0].artifact_id, "art-born");

    storage
        .update_task_status(
            "default",
            "sep-create-1",
            "owner",
            TaskStatus::new(TaskState::Working),
        )
        .await
        .unwrap();

    let fetched = storage
        .get_task("default", "sep-create-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.artifacts().len(), 1);
    assert_eq!(artifact_text(&fetched.artifacts()[0], 0), "born with task");
}

/// delete_task removes artifact records with the task: recreating the
/// same task id must not resurrect ghost artifacts.
pub async fn test_delete_task_removes_artifact_records(storage: &dyn A2aTaskStorage) {
    storage
        .create_task("default", "owner", make_task("sep-del-1", "ctx"))
        .await
        .unwrap();
    storage
        .append_artifact(
            "default",
            "sep-del-1",
            "owner",
            make_artifact("art-ghost", "should not survive delete"),
            false,
            false,
        )
        .await
        .unwrap();

    assert!(
        storage
            .delete_task("default", "sep-del-1", "owner")
            .await
            .unwrap()
    );

    storage
        .create_task("default", "owner", make_task("sep-del-1", "ctx"))
        .await
        .unwrap();
    let task = storage
        .get_task("default", "sep-del-1", "owner", None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        task.artifacts().is_empty(),
        "recreated task must not inherit artifacts from its deleted predecessor"
    );
}

/// A task's push configs go with it when retention deletes it, unless a
/// delivery of it is still outstanding. A live task keeps its configs, and
/// so does another tenant's task of the same id.
///
/// Call with a store configured for a 1-second task and event TTL.
pub async fn test_cleanup_removes_the_push_configs_of_deleted_tasks(
    atomic: &dyn A2aAtomicStore,
    events: &dyn A2aEventStore,
    configs: &dyn A2aPushNotificationStorage,
    deliveries: &dyn crate::push::A2aPushDeliveryStore,
) {
    let done = [("a", "cfg-done"), ("a", "cfg-owed")];
    let live = [("a", "cfg-live"), ("b", "cfg-done")];
    for (tenant, id) in done.iter().chain(&live) {
        atomic
            .create_task_with_events(tenant, "owner", make_task(id, "ctx-cfg"), vec![])
            .await
            .unwrap();
        configs
            .create_config(
                tenant,
                turul_a2a_proto::TaskPushNotificationConfig {
                    tenant: (*tenant).into(),
                    id: "cfg".into(),
                    task_id: (*id).into(),
                    url: "https://example.invalid/retention".into(),
                    token: String::new(),
                    authentication: None,
                },
            )
            .await
            .unwrap();
    }
    for (tenant, id) in done {
        for state in [TaskState::Working, TaskState::Completed] {
            atomic
                .update_task_status_with_events(tenant, id, "owner", TaskStatus::new(state), vec![])
                .await
                .unwrap();
        }
    }
    deliveries
        .record_pending_dispatch("a", "owner", "cfg-owed", 1)
        .await
        .unwrap();

    let has = |tenant: &'static str, id: &'static str| async move {
        configs
            .get_config(tenant, id, "cfg")
            .await
            .unwrap()
            .is_some()
    };
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    events.cleanup_expired().await.unwrap();

    assert!(!has("a", "cfg-done").await, "deleted task's config");
    assert!(has("a", "cfg-owed").await, "a delivery is still owed");
    for (tenant, id) in live {
        assert!(has(tenant, id).await, "{tenant}/{id} is live");
    }

    deliveries
        .delete_pending_dispatch("a", "cfg-owed", 1)
        .await
        .unwrap();
    events.cleanup_expired().await.unwrap();
    assert!(!has("a", "cfg-owed").await, "nothing is owed any more");
}

/// A task that outlives its events keeps numbering from where it was. A
/// number used twice would be skipped by a subscriber that had already read
/// it, and its push delivery would look already made.
///
/// Call with a store configured for a 1-second event TTL and no task TTL.
pub async fn test_sequence_continues_after_a_retained_tasks_events_expire(
    atomic: &dyn A2aAtomicStore,
    events: &dyn A2aEventStore,
) {
    let (tenant, id) = ("default", "seq-kept");
    let event = || make_status_event_for(id, "ctx-seq", "TASK_STATE_WORKING");
    atomic
        .create_task_with_events(tenant, "owner", make_task(id, "ctx-seq"), vec![event()])
        .await
        .unwrap();
    assert_eq!(events.append_event(tenant, id, event()).await.unwrap(), 2);

    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    events.cleanup_expired().await.unwrap();
    assert!(
        events
            .get_events_after(tenant, id, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(events.latest_sequence(tenant, id).await.unwrap(), 2);

    let (_, sequences) = atomic
        .update_task_status_with_events(
            tenant,
            id,
            "owner",
            TaskStatus::new(TaskState::Working),
            vec![event()],
        )
        .await
        .unwrap();
    assert_eq!(sequences, [3]);
    assert_eq!(events.append_event(tenant, id, event()).await.unwrap(), 4);
    let later: Vec<u64> = events
        .get_events_after(tenant, id, 2)
        .await
        .unwrap()
        .into_iter()
        .map(|(seq, _)| seq)
        .collect();
    assert_eq!(later, [3, 4]);
}
