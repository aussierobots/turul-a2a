//! What the server answers for every method and path of the A2A table, and for the requests
//! around its edges. Regenerate with `UPDATE_ROUTE_TABLE=1` after a deliberate change.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::Oneshot as _;
use http::{Method, Request};
use turul_http::Body;

use turul_a2a::executor::AgentExecutor;
use turul_a2a::router::AppState;
use turul_a2a::storage::InMemoryA2aStorage;
use turul_a2a_types::{Message, Task};

/// Minimal test executor that returns the agent card and stubs execute.
struct TestExecutor;

#[async_trait::async_trait]
impl AgentExecutor for TestExecutor {
    async fn execute(
        &self,
        _task: &mut Task,
        _message: &Message,
        _ctx: &turul_a2a::executor::ExecutionContext,
    ) -> Result<(), turul_a2a::error::A2aError> {
        Ok(())
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        turul_a2a_proto::AgentCard {
            name: "Test Agent".into(),
            description: "A test agent".into(),
            supported_interfaces: vec![turul_a2a_proto::AgentInterface {
                url: "http://localhost:3000".into(),
                protocol_binding: "JSONRPC".into(),
                tenant: String::new(),
                protocol_version: "1.0".into(),
            }],
            provider: None,
            version: "1.0.0".into(),
            documentation_url: None,
            capabilities: Some(turul_a2a_proto::AgentCapabilities {
                streaming: Some(true),
                push_notifications: Some(true),
                extensions: vec![],
                extended_agent_card: Some(true),
            }),
            security_schemes: HashMap::new(),
            security_requirements: vec![],
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: vec![],
            signatures: vec![],
            icon_url: None,
        }
    }
}

fn test_state() -> AppState {
    let s = InMemoryA2aStorage::new();
    AppState {
        executor: Arc::new(TestExecutor),
        task_storage: Arc::new(s.clone()),
        push_storage: Arc::new(s.clone()),
        event_store: std::sync::Arc::new(s.clone()),
        atomic_store: std::sync::Arc::new(s),
        event_broker: turul_a2a::streaming::TaskEventBroker::new(),
        middleware_stack: std::sync::Arc::new(turul_a2a::middleware::MiddlewareStack::new(vec![])),
        runtime_config: turul_a2a::server::RuntimeConfig::default(),
        in_flight: std::sync::Arc::new(turul_a2a::server::in_flight::InFlightRegistry::new()),
        cancellation_supervisor: std::sync::Arc::new(turul_a2a::storage::InMemoryA2aStorage::new()),
        push_delivery_store: None,
        push_dispatcher: None,
        service: common::service(),
        durable_executor_queue: None,
    }
}

// `compat-v03` also answers JSON-RPC at `/`, so it has a table of its own.
const TABLE: &str = if cfg!(feature = "compat-v03") {
    "tests/data/route_table_compat_v03.json"
} else {
    "tests/data/route_table.json"
};

/// Columns of each row in the table.
const COLUMNS: [&str; 7] = [
    "method",
    "path",
    "case",
    "status",
    "allow",
    "contentType",
    "body",
];

struct Probe {
    method: Method,
    path: String,
    case: &'static str,
    headers: Vec<(&'static str, &'static str)>,
    body: Vec<u8>,
}

fn probe(method: Method, path: &str) -> Probe {
    let body = if method == Method::POST {
        b"{}".to_vec()
    } else {
        Vec::new()
    };
    let mut headers = vec![("a2a-version", "1.0")];
    if method == Method::POST {
        headers.push(("content-type", "application/json"));
    }
    Probe {
        method,
        path: path.into(),
        case: "",
        headers,
        body,
    }
}

fn probes() -> Vec<Probe> {
    const OPERATIONS: [&str; 10] = [
        "/extendedAgentCard",
        "/message:send",
        "/message:stream",
        "/tasks",
        "/tasks/t-1",
        "/tasks/t-1:cancel",
        "/tasks/t-1:subscribe",
        "/tasks/t-1/pushNotificationConfigs",
        "/tasks/t-1/pushNotificationConfigs/c-1",
        "/tasks/t-1:unknown",
    ];
    let mut paths: Vec<String> = OPERATIONS.iter().map(|p| p.to_string()).collect();
    paths.extend(OPERATIONS.iter().map(|p| format!("/acme{p}")));
    for path in [
        "/.well-known/agent-card.json",
        "/jsonrpc",
        "/",
        "/nope",
        "/acme/nope",
        "/acme/jsonrpc",
    ] {
        paths.push(path.into());
    }

    let mut probes = Vec::new();
    for path in &paths {
        for method in [Method::GET, Method::POST, Method::DELETE, Method::PUT] {
            probes.push(probe(method, path));
        }
    }

    for path in [
        "/tasks/a%20b",
        "/tasks/a%2Fb",
        "/tasks/a%3Acancel",
        "/tasks/%FF",
        "/tasks/",
        "/tasks/t-1/",
        "/tasks//pushNotificationConfigs",
        "/tasks/t-1/pushNotificationConfigs/",
        "//tasks",
        "/a%20b/tasks",
    ] {
        let mut p = probe(Method::GET, path);
        p.case = "edge path";
        probes.push(p);
    }
    let mut trailing = probe(Method::POST, "/message:send/");
    trailing.case = "edge path";
    probes.push(trailing);

    for path in ["/message:send", "/jsonrpc"] {
        let mut large = probe(Method::POST, path);
        large.case = "2 MiB + 1 body";
        large.body = vec![b' '; 2 * 1024 * 1024 + 1];
        probes.push(large);

        let mut binary = probe(Method::POST, path);
        binary.case = "body not UTF-8";
        binary.body = vec![0xff, 0xfe, 0xfd];
        probes.push(binary);

        let mut unversioned = probe(Method::POST, path);
        unversioned.case = "no version";
        unversioned.headers.retain(|(n, _)| *n != "a2a-version");
        probes.push(unversioned);

        let mut text = probe(Method::POST, path);
        text.case = "text content type";
        text.headers.retain(|(n, _)| *n != "content-type");
        text.headers.push(("content-type", "text/plain"));
        probes.push(text);
    }
    probes
}

#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn the_route_table_is_unchanged() {
    let router = turul_a2a::A2aHandler::new(test_state());
    let mut rows = Vec::new();
    for p in probes() {
        let mut request = Request::builder().method(p.method.clone()).uri(&p.path);
        for (name, value) in &p.headers {
            request = request.header(*name, *value);
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::from(p.body)).unwrap())
            .await
            .unwrap();
        let header = |name| {
            response
                .headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_string())
        };
        let status = response.status().as_u16();
        let allow = header(http::header::ALLOW);
        let content_type = header(http::header::CONTENT_TYPE);
        let body = response.into_body().collect(usize::MAX).await.unwrap();
        rows.push(
            serde_json::to_string(&serde_json::json!([
                p.method.as_str(),
                p.path,
                p.case,
                status,
                allow,
                content_type,
                String::from_utf8_lossy(&body),
            ]))
            .unwrap(),
        );
    }
    let answered = format!(
        "{{\"columns\":{},\n\"rows\":[\n{}\n]}}\n",
        serde_json::to_string(&COLUMNS).unwrap(),
        rows.join(",\n")
    );

    if std::env::var_os("UPDATE_ROUTE_TABLE").is_some() {
        std::fs::write(TABLE, &answered).unwrap();
    }
    let recorded = std::fs::read_to_string(TABLE).unwrap();
    for (recorded, answered) in recorded.lines().zip(answered.lines()) {
        assert_eq!(recorded, answered);
    }
    assert_eq!(recorded, answered);
}
