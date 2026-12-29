use super::*;

#[tokio::test]
async fn fast_candidate_sends_the_model_id_unchanged_and_preserves_tools() {
    // Given: builtinで能力が既知のモデルと、同じモデルを速度 fast で使う候補。
    let (model, requests) = routed_model_with_speed(
        Ok(response()),
        "gpt-4o",
        None,
        None,
        config::ModelSpeed::Fast,
    );
    let tools = vec![ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: "read_file".into(),
        description: "Read".into(),
        input_schema: serde_json::json!({"type": "object"}),
    }];
    // When: tool付きのルートを解決して送信する。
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
                run_id: "fast".into(),
                model_preference: None,
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &tools,
        )
        .await
        .expect("fast route is eligible");
    // Then: base IDとpriority、全toolがcanonical requestへ渡る。
    let recorded = requests.lock().expect("requests");
    assert_eq!(recorded[0].model, "gpt-4o");
    assert_eq!(
        recorded[0].service_tier,
        Some(providers::ServiceTier::Priority)
    );
    assert_eq!(recorded[0].tools, tools);
}

#[tokio::test]
async fn explicit_fast_preference_sends_priority_for_the_same_model_id() {
    // Given: 速度 standard の候補と、速度 fast の明示選択 / When: complete
    // Then: モデル ID はそのまま、tier だけ priority になる。
    let (model, requests) = routed_model(Ok(response()), "gpt-x", None);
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
                run_id: "fast-preference".into(),
                model_preference: Some(crate::ModelPreference {
                    profile: "local".into(),
                    model: None,
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: config::ModelSpeed::Fast,
                }),
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &[],
        )
        .await
        .expect("explicit fast request");
    let recorded = requests.lock().expect("requests");
    assert_eq!(recorded[0].model, "gpt-x");
    assert_eq!(
        recorded[0].service_tier,
        Some(providers::ServiceTier::Priority)
    );
}

#[tokio::test]
async fn standard_model_omits_service_tier() {
    // Given: standard ID / When: complete / Then: tierは未指定。
    let (model, requests) = routed_model(Ok(response()), "gpt-x", None);
    complete(&model, "standard")
        .await
        .expect("standard request");
    let recorded = requests.lock().expect("requests");
    assert_eq!(recorded[0].model, "gpt-x");
    assert_eq!(recorded[0].service_tier, None);
}

fn read_tool() -> ToolSpec {
    ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: "read".into(),
        description: "read input".into(),
        input_schema: serde_json::json!({"type":"object"}),
    }
}

#[tokio::test]
async fn openai_responses_requests_carry_every_generation_field() {
    // Given: an OpenAI Responses profile, whose wire keeps temperature, the output
    // limit, reasoning effort and service tier, with all four configured.
    let (mut model, requests) = routed_model_with_speed(
        Ok(response()),
        "model-a",
        None,
        Some("high"),
        config::ModelSpeed::Fast,
    );
    let profile = &mut model.providers.get_mut("local").unwrap().profile;
    profile.provider_type = ProviderType::OpenAi;
    profile.api_protocol = model::ApiProtocol::OpenAiResponses;
    // When
    model
        .complete(
            &AgentInvocationContext::default(),
            Role::Worker,
            &[],
            &[read_tool()],
        )
        .await
        .unwrap();
    // Then: every generation field reaches the provider request.
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded[0].model, "model-a");
    assert_eq!(recorded[0].temperature, Some(0.25));
    assert_eq!(recorded[0].max_tokens, Some(321));
    assert_eq!(recorded[0].reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        recorded[0].service_tier,
        Some(providers::ServiceTier::Priority)
    );
}

// The live route takes the same judgement of what an adapter can send as the configuration
// check: `ApiProtocolConfig::attribute_problem`. The expectations are listed by protocol, not
// derived from that function.
#[tokio::test]
async fn a_speed_is_sent_exactly_where_the_adapter_sends_that_tier() {
    use model::ApiProtocol::{
        AnthropicMessages, CursorAgent, OpenAiCodexResponses, OpenAiCompletions, OpenAiResponses,
    };
    let cases = [
        (AnthropicMessages, false, false),
        (CursorAgent, false, false),
        (OpenAiCompletions, true, false),
        (OpenAiResponses, true, false),
        (OpenAiCodexResponses, true, true),
    ];
    for (protocol, fast, ultrafast) in cases {
        for (speed, tier, accepted) in [
            (
                config::ModelSpeed::Fast,
                providers::ServiceTier::Priority,
                fast,
            ),
            (
                config::ModelSpeed::Ultrafast,
                providers::ServiceTier::Ultrafast,
                ultrafast,
            ),
        ] {
            let (mut model, requests) = routed_model(Ok(response()), "model-a", None);
            let profile = &mut model.providers.get_mut("local").unwrap().profile;
            profile.api_protocol = protocol;
            let attributes = config::ModelAttributes::new(speed, config::DaybreakAccess::Off);
            assert_eq!(
                profile.attribute_problem(attributes).is_none(),
                accepted,
                "{protocol:?} {speed:?}: the shared judgement"
            );
            let invocation = AgentInvocationContext {
                model_preference: Some(crate::ModelPreference {
                    profile: "local".into(),
                    model: Some("model-a".into()),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed,
                }),
                ..Default::default()
            };
            let result = model
                .complete(&invocation, Role::Worker, &[], &[read_tool()])
                .await;
            assert_eq!(result.is_ok(), accepted, "{protocol:?} {speed:?}");
            let recorded = requests.lock().unwrap();
            if accepted {
                assert_eq!(recorded[0].model, "model-a", "{protocol:?} {speed:?}");
                assert_eq!(recorded[0].service_tier, Some(tier), "{protocol:?}");
            } else {
                assert!(recorded.is_empty(), "{protocol:?} {speed:?}");
            }
        }
    }
}
