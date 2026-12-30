//! Showcase agent for the skill-invocation dispatcher profile.
//!
//! Two manifest-backed skills (`echo_loud`, `reverse`) are registered in an
//! `InMemorySkillRegistry`. The agent advertises the profile URI
//! `https://turul.dev/a2a/extensions/skill-invocation/v1` in its
//! `AgentCapabilities.extensions`. Clients activate the profile by sending
//! the `A2A-Extensions` HTTP header and placing the target skill id in
//! `Message.metadata["a2a.skillId"]` (with optional inputs in
//! `Message.metadata["a2a.skillParams"]`).
//!
//! The framework's transport layer handles header parsing, advertisement
//! validation, and echo on the response, and reports the negotiated
//! extensions to the executor as `ExecutionContext::activated_extensions`.
//! This example focuses on the adopter side: dispatching on the metadata
//! keys only when the client activated the profile.
//!
//! Run:
//!   cargo run -p skill-dispatch-profile-agent

use std::sync::Arc;
use turul_rt::net::Net;

use async_trait::async_trait;
use serde_json::{Value, json};
use turul_a2a::A2aServer;
use turul_a2a::card_builder::AgentCardBuilder;
use turul_a2a::error::A2aError;
use turul_a2a::event_sink::EventSink;
use turul_a2a::executor::{AgentExecutor, ExecutionContext};
use turul_a2a::profiles::{
    SKILL_ID_METADATA_KEY, SKILL_INVOCATION_PROFILE_V1, SKILL_PARAMS_METADATA_KEY,
};
use turul_a2a_patterns::{
    InMemorySkillRegistry, ProgressState, SinkError, SkillCard, SkillError, SkillHandler,
    SkillProgressSink, SkillRegistry,
};
use turul_a2a_types::pbjson::value_to_json;
use turul_a2a_types::{Artifact, Message, Part, Task};

const DEFAULT_BIND_PORT: u16 = 3015;

// Manifests embedded so the binary is self-contained; the source files
// under `skills/<name>/` are the canonical reference for adopters.
fn echo_loud_card() -> Result<SkillCard, turul_a2a_patterns::ManifestError> {
    SkillCard::from_embedded(
        "echo-loud",
        include_str!("../skills/echo-loud/SKILL.md"),
        &[
            (
                "assets/input.schema.json",
                include_str!("../skills/echo-loud/assets/input.schema.json"),
            ),
            (
                "assets/output.schema.json",
                include_str!("../skills/echo-loud/assets/output.schema.json"),
            ),
        ],
    )
}
fn reverse_card() -> Result<SkillCard, turul_a2a_patterns::ManifestError> {
    SkillCard::from_embedded(
        "reverse",
        include_str!("../skills/reverse/SKILL.md"),
        &[
            (
                "assets/input.schema.json",
                include_str!("../skills/reverse/assets/input.schema.json"),
            ),
            (
                "assets/output.schema.json",
                include_str!("../skills/reverse/assets/output.schema.json"),
            ),
        ],
    )
}

// ---------------------------------------------------------------------------
// EventSink bridge. Local newtype so we can `impl SkillProgressSink`
// without violating Rust's orphan rule.
// ---------------------------------------------------------------------------

struct ExampleProgressSink {
    event_sink: EventSink,
}

#[async_trait]
impl SkillProgressSink for ExampleProgressSink {
    async fn set_status(
        &self,
        state: ProgressState,
        message: Option<Message>,
    ) -> Result<(), SinkError> {
        let task_state = match state {
            ProgressState::Working => turul_a2a_types::TaskState::Working,
            ProgressState::InputRequired => turul_a2a_types::TaskState::InputRequired,
            ProgressState::AuthRequired => turul_a2a_types::TaskState::AuthRequired,
            _ => turul_a2a_types::TaskState::Working,
        };
        self.event_sink
            .set_status(task_state, message)
            .await
            .map(|_seq| ())
            .map_err(map_event_sink_error)
    }

    async fn emit_artifact(
        &self,
        artifact: Artifact,
        append: bool,
        last_chunk: bool,
    ) -> Result<(), SinkError> {
        self.event_sink
            .emit_artifact(artifact, append, last_chunk)
            .await
            .map(|_seq| ())
            .map_err(map_event_sink_error)
    }

    fn is_closed(&self) -> bool {
        self.event_sink.is_closed()
    }

    fn heartbeat(&self) {
        self.event_sink.heartbeat();
    }
}

/// Maps `turul_a2a::A2aError` from the framework `EventSink` into
/// `turul_a2a_patterns::SinkError`. The patterns crate cannot depend on
/// `turul-a2a`, so each example bridge carries its own mapper. A typed
/// match on `InvalidRequest { message }` with a literal "EventSink is
/// closed" prefix is the least-brittle way to detect the closed-sink
/// race today.
fn map_event_sink_error(err: A2aError) -> SinkError {
    match err {
        A2aError::InvalidRequest { message } if message.starts_with("EventSink is closed") => {
            SinkError::Closed
        }
        other => SinkError::Backend(other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Skill: echo_loud — uppercases the `text` input.
// ---------------------------------------------------------------------------

struct EchoLoudSkill {
    card: SkillCard,
}

#[async_trait]
impl SkillHandler for EchoLoudSkill {
    async fn run(&self, params: Value, sink: &dyn SkillProgressSink) -> Result<Value, SkillError> {
        self.card
            .validate_input(&params)
            .map_err(|e| SkillError::InvalidRequest(format!("inputSchema violation: {e}")))?;

        let text = params
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| SkillError::InvalidRequest("missing string `text`".into()))?;

        let _ = sink.set_status(ProgressState::Working, None).await;

        let result = json!({ "shouted": text.to_uppercase() });

        self.card
            .validate_output(&result)
            .map_err(|e| SkillError::Internal(format!("outputSchema violation: {e}")))?;

        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Skill: reverse — reverses the `text` input character-by-character.
// ---------------------------------------------------------------------------

struct ReverseSkill {
    card: SkillCard,
}

#[async_trait]
impl SkillHandler for ReverseSkill {
    async fn run(&self, params: Value, sink: &dyn SkillProgressSink) -> Result<Value, SkillError> {
        self.card
            .validate_input(&params)
            .map_err(|e| SkillError::InvalidRequest(format!("inputSchema violation: {e}")))?;

        let text = params
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| SkillError::InvalidRequest("missing string `text`".into()))?;

        let _ = sink.set_status(ProgressState::Working, None).await;

        let reversed: String = text.chars().rev().collect();
        let result = json!({ "reversed": reversed });

        self.card
            .validate_output(&result)
            .map_err(|e| SkillError::Internal(format!("outputSchema violation: {e}")))?;

        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// AgentExecutor — the dispatcher. Reads `Message.metadata["a2a.skillId"]`
// and routes to the registry, or fails the task if the metadata is absent.
// ---------------------------------------------------------------------------

struct DispatcherExecutor {
    registry: Arc<InMemorySkillRegistry>,
    agent_card: turul_a2a_proto::AgentCard,
}

impl DispatcherExecutor {
    async fn build() -> Result<Self, Box<dyn std::error::Error>> {
        let echo_card = echo_loud_card().map_err(|e| format!("parse echo_loud SKILL.md: {e}"))?;
        let reverse_card = reverse_card().map_err(|e| format!("parse reverse SKILL.md: {e}"))?;

        let echo_agent_skill = echo_card.to_agent_skill();
        let reverse_agent_skill = reverse_card.to_agent_skill();

        let registry = Arc::new(InMemorySkillRegistry::new());

        let echo_handler: Arc<dyn SkillHandler> = Arc::new(EchoLoudSkill {
            card: echo_card.clone(),
        });
        registry
            .register_manifest(echo_card, echo_handler)
            .await
            .map_err(|e| format!("register echo_loud: {e}"))?;

        let reverse_handler: Arc<dyn SkillHandler> = Arc::new(ReverseSkill {
            card: reverse_card.clone(),
        });
        registry
            .register_manifest(reverse_card, reverse_handler)
            .await
            .map_err(|e| format!("register reverse: {e}"))?;

        let extension = turul_a2a_proto::AgentExtension {
            uri: SKILL_INVOCATION_PROFILE_V1.to_string(),
            description: "Skill-invocation dispatch via Message.metadata \
                          (a2a.skillId + a2a.skillParams)."
                .to_string(),
            required: false,
            params: None,
        };

        let agent_card = AgentCardBuilder::new("Skill Dispatch Profile Agent", "0.1.0")
            .description(
                "Multi-skill agent that demonstrates the skill-invocation dispatcher \
                 profile: clients activate the profile via the A2A-Extensions header \
                 and target a skill by setting Message.metadata[\"a2a.skillId\"].",
            )
            .url(
                format!("http://localhost:{DEFAULT_BIND_PORT}/jsonrpc"),
                "JSONRPC",
                "1.0",
            )
            .provider("turul-a2a", "https://github.com/aussierobots/turul-a2a")
            .streaming(true)
            .default_input_modes(vec!["text/plain", "application/json"])
            .default_output_modes(vec!["application/json"])
            .extension(extension)
            .skill(echo_agent_skill)
            .skill(reverse_agent_skill)
            .build()?;

        Ok(Self {
            registry,
            agent_card,
        })
    }
}

/// Whether the client activated the skill-invocation profile on this
/// request (the framework lists only extensions this agent advertises).
fn profile_activated(ctx: &ExecutionContext) -> bool {
    ctx.activated_extensions
        .iter()
        .any(|uri| uri == SKILL_INVOCATION_PROFILE_V1)
}

/// Inspect `Message.metadata` for the two reserved profile keys and
/// return `(skill_id, params)`. Returns `None` for `skill_id` if the key
/// is absent (the caller treats this as "profile not activated" and
/// fails the task explanatorily).
///
/// `a2a.skillParams` is optional; absence is mapped to an empty object so
/// downstream schema validation still has a well-formed input to check.
fn extract_dispatch_payload(message: &Message) -> (Option<String>, Value) {
    let Some(metadata) = message.metadata() else {
        return (None, json!({}));
    };

    let skill_id = metadata
        .fields
        .get(SKILL_ID_METADATA_KEY)
        .map(|v| value_to_json(v.clone()))
        .and_then(|v| v.as_str().map(str::to_string));

    let params = metadata
        .fields
        .get(SKILL_PARAMS_METADATA_KEY)
        .map(|v| value_to_json(v.clone()))
        .unwrap_or_else(|| json!({}));

    (skill_id, params)
}

#[async_trait]
impl AgentExecutor for DispatcherExecutor {
    async fn execute(
        &self,
        task: &mut Task,
        message: &Message,
        ctx: &ExecutionContext,
    ) -> Result<(), A2aError> {
        // Dispatch only when the client activated the profile. Without
        // activation, `a2a.skillId` (if any) is not a routing request:
        // the un-targeted path fails the task with guidance. A client
        // that activated the profile without a string `a2a.skillId`
        // never reaches here — the framework rejects that as
        // InvalidParams.
        let payload = profile_activated(ctx).then(|| extract_dispatch_payload(message));
        let Some((Some(skill_id), params)) = payload else {
            let metadata_keys = message.metadata_keys();
            task.fail(format!(
                "Skill dispatch requires header `A2A-Extensions: {SKILL_INVOCATION_PROFILE_V1}` \
                 and Message.metadata[\"{SKILL_ID_METADATA_KEY}\"] (string), with inputs in \
                 `{SKILL_PARAMS_METADATA_KEY}`. Observed metadata keys: {metadata_keys:?}."
            ));
            return Ok(());
        };

        tracing::info!(
            target: "skill-dispatch-profile-agent",
            skill_id = %skill_id,
            "dispatching to skill",
        );

        let handler =
            self.registry
                .handler(&skill_id)
                .await
                .ok_or_else(|| A2aError::InvalidRequest {
                    message: format!("unknown skill id `{skill_id}`"),
                })?;

        let sink = ExampleProgressSink {
            event_sink: ctx.events.clone(),
        };

        match handler.run(params, &sink).await {
            Ok(output) => {
                let artifact_id = uuid::Uuid::now_v7().to_string();
                let payload = serde_json::to_string(&output).unwrap_or_else(|_| "{}".to_string());
                let artifact = Artifact::new(artifact_id, vec![Part::text(payload)])
                    .with_name(skill_id.clone());
                ctx.events
                    .emit_artifact(artifact, false, true)
                    .await
                    .map_err(|e| A2aError::Internal(format!("emit_artifact: {e}")))?;
                task.complete();
                Ok(())
            }
            Err(SkillError::InvalidRequest(msg)) => Err(A2aError::InvalidRequest { message: msg }),
            Err(SkillError::Internal(msg)) => Err(A2aError::Internal(msg)),
            Err(e @ SkillError::Rejected { .. }) => Err(A2aError::Internal(e.to_string())),
            Err(other) => Err(A2aError::Internal(format!("unhandled SkillError: {other}"))),
        }
    }

    fn agent_card(&self) -> turul_a2a_proto::AgentCard {
        self.agent_card.clone()
    }
}

#[turul_rt::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let executor = DispatcherExecutor::build().await?;

    let port = std::env::var("A2A_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_BIND_PORT);

    let listener = Net::current()?.bind(([0, 0, 0, 0], port).into()).await?;
    let mut server = A2aServer::builder()
        .executor(executor)
        .build()?
        .serve(listener)?;

    // The address actually bound: `A2A_PORT=0` lets the OS pick a free
    // port, and the smoke tests read it from this line.
    let port = server.local_addr().port();
    println!(
        "Skill Dispatch Profile Agent listening on http://{}",
        server.local_addr()
    );
    println!("Agent card: http://localhost:{port}/.well-known/agent-card.json");
    println!();
    println!("Try (activates the skill-invocation profile):");
    println!("  curl -X POST http://localhost:{port}/message:send \\");
    println!("    -H 'Content-Type: application/json' -H 'a2a-version: 1.0' \\");
    println!("    -H 'A2A-Extensions: {SKILL_INVOCATION_PROFILE_V1}' \\");
    println!(
        "    -d '{{\"message\":{{\"messageId\":\"1\",\"role\":\"ROLE_USER\",\"parts\":[{{\"text\":\"hi\"}}],\"metadata\":{{\"a2a.skillId\":\"echo_loud\",\"a2a.skillParams\":{{\"text\":\"hi\"}}}}}}}}'"
    );

    Err(server.failed().await.into())
}

// ---------------------------------------------------------------------------
// Unit tests for the dispatch metadata extractor.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unit {
    use super::*;
    use std::collections::HashMap;
    use turul_a2a_types::pbjson::json_object_to_struct;
    use turul_a2a_types::{Part, Role};

    fn message_with_metadata(meta: HashMap<String, Value>) -> Message {
        let inner = turul_a2a_proto::Message {
            message_id: "m-1".into(),
            role: turul_a2a_proto::Role::User.into(),
            parts: vec![turul_a2a_proto::Part {
                content: Some(turul_a2a_proto::part::Content::Text("hi".into())),
                metadata: None,
                filename: String::new(),
                media_type: String::new(),
            }],
            context_id: String::new(),
            task_id: String::new(),
            extensions: vec![],
            metadata: Some(json_object_to_struct(meta)),
            reference_task_ids: vec![],
        };
        Message::try_from(inner).expect("message conversion")
    }

    #[test]
    fn extract_returns_none_when_no_metadata() {
        let msg = Message::new("m-1", Role::User, vec![Part::text("hi")]);
        let (id, params) = extract_dispatch_payload(&msg);
        assert!(id.is_none());
        assert_eq!(params, json!({}));
    }

    #[test]
    fn extract_reads_skill_id_and_params() {
        let mut meta = HashMap::new();
        meta.insert(SKILL_ID_METADATA_KEY.to_string(), json!("echo_loud"));
        meta.insert(
            SKILL_PARAMS_METADATA_KEY.to_string(),
            json!({ "text": "hi" }),
        );
        let msg = message_with_metadata(meta);
        let (id, params) = extract_dispatch_payload(&msg);
        assert_eq!(id.as_deref(), Some("echo_loud"));
        assert_eq!(params, json!({ "text": "hi" }));
    }

    #[test]
    fn extract_params_default_empty_object_when_absent() {
        let mut meta = HashMap::new();
        meta.insert(SKILL_ID_METADATA_KEY.to_string(), json!("reverse"));
        let msg = message_with_metadata(meta);
        let (id, params) = extract_dispatch_payload(&msg);
        assert_eq!(id.as_deref(), Some("reverse"));
        assert_eq!(params, json!({}));
    }

    #[test]
    fn echo_loud_manifest_parses() {
        let card = echo_loud_card().expect("echo_loud SKILL.md parses");
        assert_eq!(card.id, "echo_loud");
        assert!(card.input_schema.is_some());
        assert!(card.output_schema.is_some());
    }

    #[test]
    fn reverse_manifest_parses() {
        let card = reverse_card().expect("reverse SKILL.md parses");
        assert_eq!(card.id, "reverse");
        assert!(card.input_schema.is_some());
        assert!(card.output_schema.is_some());
    }
}
