use super::*;
use crate::ModelPreference;

fn specs() -> Vec<ToolSpec> {
    vec![ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: "read".into(),
        description: String::new(),
        input_schema: serde_json::json!({"type": "object"}),
    }]
}

#[tokio::test]
async fn tools_follow_declaration_when_preferred_model_support_is_unknown_or_unsupported() {
    // Given: an explicitly selected model with unknown or unsupported tools.
    for confirmed in [false, true] {
        let (mut model, requests) = routed_model(Ok(response()), "custom", None);
        let mut catalog = ModelCatalog::new();
        catalog.merge_discovered(vec!["custom".into()]);
        if confirmed {
            let entry = catalog.get("custom").expect("placeholder").clone();
            catalog.merge_models_dev(vec![entry]);
        }
        model.router = Router::new(
            vec![profile("custom", &["custom"])],
            &RoutingConfig::default(),
            catalog,
        )
        .expect("router");
        // When: assembling the provider request with tool specs.
        model
            .complete(
                &AgentInvocationContext {
                    summary_stage: Default::default(),
                    video_history: Default::default(),
                    sdk_boundary: None,
                    model_system_destination: None,
                    review_basis: None,
                    btw: None,
                    attempts: None,
                    turn: None,
                    category: None,
                    run_id: "run".into(),
                    model_preference: Some(ModelPreference {
                        profile: "local".into(),
                        model: Some("custom".into()),
                        reasoning_effort: None,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }),
                    purpose: Default::default(),
                    cache_observation: None,
                },
                Role::Worker,
                &[],
                &specs(),
            )
            .await
            .expect("text-only degradation");
        // Then: only an explicit unsupported declaration strips tool specs.
        assert_eq!(
            requests.lock().expect("requests")[0].tools.is_empty(),
            confirmed
        );
    }
}

#[tokio::test]
async fn automatic_tool_flow_proceeds_when_model_support_is_unknown() {
    // Given: a discovered model is the only routed candidate.
    let (model, requests) = routed_model(Ok(response()), "custom", None);
    // When: tools are required by an automatic flow.
    let result = model
        .complete(
            &AgentInvocationContext {
                summary_stage: Default::default(),
                video_history: Default::default(),
                sdk_boundary: None,
                model_system_destination: None,
                review_basis: None,
                btw: None,
                attempts: None,
                turn: None,
                category: None,
                run_id: "run".into(),
                model_preference: None,
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &specs(),
        )
        .await;
    // Then: unknown capability is treated as eligible and the provider is called.
    result.expect("unknown capability must not fail routing");
    assert_eq!(requests.lock().expect("requests").len(), 1);
}

#[tokio::test]
async fn tool_specs_are_unchanged_when_canonical_support_is_supported() {
    // Given: a model with tool support confirmed by external metadata.
    let (mut model, requests) = routed_model(Ok(response()), "gpt-4o", None);
    let mut catalog = ModelCatalog::new();
    catalog.merge_discovered(vec!["gpt-4o".into()]);
    let mut entry = catalog.get("gpt-4o").expect("fixture model").clone();
    entry.capabilities.tool_calling = true;
    catalog.merge_models_dev(vec![entry]);
    model.router = Router::new(
        vec![model.providers["local"].profile.clone()],
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([(
                "worker".into(),
                vec![RouteCandidateConfig {
                    profile: "local".into(),
                    model: None,
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }],
            )]),
        },
        catalog,
    )
    .expect("valid fixture route");
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
    let tools = specs();
    // When: completing a tool flow.
    model
        .complete(
            &AgentInvocationContext {
                summary_stage: Default::default(),
                video_history: Default::default(),
                sdk_boundary: None,
                model_system_destination: None,
                review_basis: None,
                btw: None,
                attempts: None,
                turn: None,
                category: None,
                run_id: "run".into(),
                model_preference: None,
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &tools,
        )
        .await
        .expect("supported route");
    // Then: tool specs reach the provider unchanged.
    assert_eq!(requests.lock().expect("requests")[0].tools, tools);
}
