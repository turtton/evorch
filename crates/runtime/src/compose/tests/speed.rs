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
