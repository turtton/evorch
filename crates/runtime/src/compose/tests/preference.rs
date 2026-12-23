use super::*;
use crate::ModelPreference;

fn fixture() -> (RoutedModel, Arc<Mutex<Vec<ChatRequest>>>) {
    let (mut model, requests) = routed_model(Ok(response()), "model-a", None);
    let mut preferred = profile("model-b", &["model-b", "override-b"]);
    preferred.name = "profile-b".into();
    model.providers.insert(
        preferred.name.clone(),
        ComposedProvider {
            profile: preferred,
            client: Arc::new(StubClient {
                result: Ok(response()),
                requests: Arc::new(Mutex::new(Vec::new())),
            }),
            auth: ProviderAuth::new("secret-b"),
            subscription: None,
        },
    );
    model.verification = tokio::sync::OnceCell::new_with(Some(BTreeMap::from([
        ("local".into(), Ok(Vec::new())),
        ("profile-b".into(), Ok(Vec::new())),
    ])));
    (model, requests)
}

#[tokio::test]
async fn catalog_timeout_and_rate_limit_cannot_become_model_absence() {
    for (error, category) in [
        (ProviderError::Timeout, "timed out"),
        (ProviderError::RateLimited { retry_after: None }, "429"),
    ] {
        let (mut model, requests) = fixture();
        model.verification =
            tokio::sync::OnceCell::new_with(Some(BTreeMap::from([("local".into(), Err(error))])));
        let invocation = AgentInvocationContext {
            model_preference: Some(ModelPreference {
                profile: "local".into(),
                model: None,
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..Default::default()
        };
        let reason = model
            .admit(&invocation, Role::Worker)
            .await
            .unwrap_err()
            .to_string();
        assert!(reason.contains(category), "{reason}");
        assert!(!reason.contains("not advertised"), "{reason}");
        assert!(requests.lock().unwrap().is_empty());
    }
}

async fn preferred(
    model: &RoutedModel,
    preference: Option<ModelPreference>,
) -> Result<ChatResponse, RuntimeError> {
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
                run_id: "run-preference".into(),
                model_preference: preference,
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &[],
        )
        .await
}

#[tokio::test]
async fn complete_uses_model_preference_over_routing_rules() {
    // Given: only local is routed; profile-b has a distinct recording client.
    let (mut model, requests) = fixture();
    let preferred_requests = Arc::new(Mutex::new(Vec::new()));
    model.providers.get_mut("profile-b").unwrap().client = Arc::new(StubClient {
        result: Ok(response()),
        requests: preferred_requests.clone(),
    });
    // When
    let result = preferred(
        &model,
        Some(ModelPreference {
            profile: "profile-b".into(),
            model: Some("override-b".into()),
            reasoning_effort: Some("high".into()),
            daybreak: Default::default(),
            speed: Default::default(),
        }),
    )
    .await;
    // Then: the selection's effort travels with it.
    assert_eq!(result, Ok(response()));
    assert!(requests.lock().unwrap().is_empty());
    let recorded = preferred_requests.lock().unwrap();
    assert_eq!(recorded[0].model, "override-b");
    assert_eq!(recorded[0].reasoning_effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn complete_rejects_unknown_preferred_profile() {
    // Given
    let (model, requests) = fixture();
    // When
    let result = preferred(
        &model,
        Some(ModelPreference {
            profile: "missing".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
    )
    .await;
    // Then
    assert!(matches!(result, Err(RuntimeError::Model { reason }) if reason.contains("missing")));
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn complete_falls_back_to_router_when_preference_none() {
    // Given
    let (model, requests) = fixture();
    // When
    assert_eq!(preferred(&model, None).await, Ok(response()));
    // Then
    assert_eq!(requests.lock().unwrap()[0].model, "model-a");
}

#[tokio::test]
async fn complete_rejects_unlisted_preferred_model() {
    // Given
    let (model, _) = fixture();
    // When
    let result = preferred(
        &model,
        Some(ModelPreference {
            profile: "profile-b".into(),
            model: Some("missing-model".into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
    )
    .await;
    // Then
    assert!(
        matches!(result, Err(RuntimeError::Model { reason }) if reason.contains("missing-model") && reason.contains("profile-b"))
    );
}

#[tokio::test]
async fn preferred_failure_preserves_detail_without_fallback() {
    // Given
    let (mut model, requests) = fixture();
    model.providers.get_mut("profile-b").unwrap().client = Arc::new(StubClient {
        result: Err(ProviderError::Http {
            status: 401,
            body: "bad secret-b".into(),
        }),
        requests: Arc::new(Mutex::new(Vec::new())),
    });
    // When
    let result = preferred(
        &model,
        Some(ModelPreference {
            profile: "profile-b".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
    )
    .await;
    // Then
    let Err(RuntimeError::Model { reason }) = result else {
        panic!("model error expected")
    };
    assert!(reason.contains("profile=profile-b model=model-b"));
    assert!(reason.contains("401") && reason.contains("bad ***"));
    assert!(!reason.contains("secret-b"));
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
fn routed_model_lists_available_profiles() {
    // Given
    let (model, _) = fixture();
    // When
    let summaries = model.available_profiles();
    // Then: stable lexical order, no credentials.
    assert_eq!(
        summaries,
        vec![
            ProfileSummary {
                name: "local".into(),
                provider_type: ProviderType::OpenAiCompatible,
                models: vec!["model-a".into(), "model-a".into()],
                default_model: Some("model-a".into()),
                effort_levels: BTreeMap::new(),
                api_protocol: model::ApiProtocol::OpenAiCompletions,
                supports_fast: false,
            },
            ProfileSummary {
                name: "profile-b".into(),
                provider_type: ProviderType::OpenAiCompatible,
                models: vec!["model-b".into(), "override-b".into()],
                default_model: Some("model-b".into()),
                effort_levels: BTreeMap::new(),
                api_protocol: model::ApiProtocol::OpenAiCompletions,
                supports_fast: false,
            },
        ]
    );
}

// Given: a routed model whose applied configuration turns Fast on for one profile
// When: the profiles are listed
// Then: only that profile reports `supports_fast`
#[test]
fn routed_model_reports_the_applied_supports_fast() {
    let (mut model, _) = fixture();
    model.provider_configs.insert(
        "local".into(),
        config::ProviderProfileConfig {
            supports_fast: true,
            ..Default::default()
        },
    );
    let fast: Vec<_> = model
        .available_profiles()
        .into_iter()
        .map(|summary| (summary.name, summary.supports_fast))
        .collect();
    assert_eq!(
        fast,
        vec![("local".to_owned(), true), ("profile-b".to_owned(), false)]
    );
}

#[test]
fn switchable_profiles_follow_live_replacement() {
    // Given
    let (routed, _) = fixture();
    let expected = routed.available_profiles();
    let model = SwitchableModel::new(Arc::new(routed));
    assert_eq!(model.available_profiles(), expected);
    // When
    model.replace(Arc::new(UnconfiguredModel));
    // Then
    assert!(model.available_profiles().is_empty());
}
