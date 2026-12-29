//! `SkillDescriptor.params_schema` is the single source of truth:
//! derived from the manifest's input schema for manifest-backed skills,
//! supplied once at registration for programmatic skills. There is no
//! second authoritative surface.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use turul_a2a_patterns::{
    InMemorySkillRegistry, SkillCard, SkillError, SkillHandler, SkillProgressSink, SkillRegistry,
};

const MANIFEST_WITH_SCHEMA: &str = r#"---
name: greet
description: hi
metadata:
  a2a-input-modes: '["text/plain"]'
  a2a-input-schema: assets/input.schema.json
  a2a-name: Greet
  a2a-output-modes: '["text/plain"]'
---
hello {{ name }}
"#;

const INPUT_SCHEMA: &str =
    r#"{"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}"#;

struct Noop;

#[async_trait]
impl SkillHandler for Noop {
    async fn run(
        &self,
        _params: Value,
        _sink: &dyn SkillProgressSink,
    ) -> Result<Value, SkillError> {
        Ok(json!({}))
    }
}

/// Positive: a manifest-backed skill's `params_schema` is exactly the
/// manifest's input schema — derived, not duplicated.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn manifest_backed_descriptor_uses_manifest_input_schema() {
    let skill = turul_agent_skills::load_str("greet", MANIFEST_WITH_SCHEMA)
        .expect("manifest must load")
        .skill;
    let card = SkillCard::from_skill(&skill, |path| {
        (path == "assets/input.schema.json").then(|| INPUT_SCHEMA.to_string())
    })
    .expect("manifest must project");
    let expected_schema = card.input_schema.clone();

    let reg = InMemorySkillRegistry::new();
    reg.register_manifest(card, Arc::new(Noop)).await.unwrap();

    let descriptor = reg.describe("greet").await.expect("registered");
    assert_eq!(
        descriptor.params_schema, expected_schema,
        "params_schema must equal the manifest input schema (single source of truth)"
    );
}

/// Negative: a programmatic skill's `params_schema` is the one supplied
/// at registration; the registry exposes it verbatim, with no second
/// override surface.
#[turul_rt::test(runtime = turul_rt_tokio::Runtime)]
async fn programmatic_descriptor_carries_registration_schema() {
    let reg = InMemorySkillRegistry::new();
    let supplied = json!({"type": "object", "properties": {"q": {"type": "string"}}});
    let agent_skill = turul_a2a_proto::AgentSkill {
        id: "echo".to_string(),
        name: "Echo".to_string(),
        description: "echoes the input".to_string(),
        tags: vec![],
        examples: vec![],
        input_modes: vec!["text/plain".to_string()],
        output_modes: vec!["text/plain".to_string()],
        security_requirements: vec![],
    };
    reg.register_programmatic(agent_skill, Some(supplied.clone()), Arc::new(Noop))
        .await
        .unwrap();

    let descriptor = reg.describe("echo").await.expect("registered");
    assert_eq!(descriptor.params_schema, Some(supplied));
}
