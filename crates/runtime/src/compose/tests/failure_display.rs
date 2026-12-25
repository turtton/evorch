//! What the user and the parent are told when a route cannot serve a request, per backend: only a
//! Claude API-key profile (`ProviderTypeConfig::Anthropic`) gets the recovery wording and the
//! reason-first shortening; every other profile, the Claude Agent SDK included, keeps its text and
//! its position-based cut as they were.

use config::{ChainEntryConfig, ProviderTypeConfig};

use super::reasoning_continuation::EffortRefuser;
use super::sdk_recovery::{invocation, work};
use super::*;

const LISTING_FAILURE: &str = "Anthropic Models API (/v1/models) request failed";

/// One profile and model with the given names, type and client, verified as `verification`.
fn named(
    profile_name: &str,
    model_id: &str,
    provider_type: ProviderTypeConfig,
    client: Arc<dyn ProviderClient>,
    verification: Result<Vec<String>, ProviderError>,
) -> RoutedModel {
    let (mut model, _) = routed_model(Ok(response()), "model-a", None);
    let mut catalog = ModelCatalog::new();
    let mut profile = profile(model_id, &[model_id]);
    profile.name = profile_name.to_owned();
    catalog.merge_discovered(profile.models.clone());
    model.providers.clear();
    model.providers.insert(
        profile_name.to_owned(),
        ComposedProvider {
            profile: profile.clone(),
            client,
            auth: ProviderAuth::new("secret-0"),
            subscription: None,
        },
    );
    model.agents.worker.base.models = vec![ChainEntryConfig::with_effort("route-0", "xhigh")];
    model.router = Router::new(
        vec![profile],
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([(
                "route-0".into(),
                vec![RouteCandidateConfig {
                    profile: profile_name.to_owned(),
                    model: None,
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }],
            )]),
        },
        catalog,
    )
    .unwrap();
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
    model.verification = tokio::sync::OnceCell::new_with(Some(BTreeMap::from([(
        profile_name.to_owned(),
        verification,
    )])));
    model.provider_configs.insert(
        profile_name.to_owned(),
        config::ProviderProfileConfig {
            provider_type,
            ..Default::default()
        },
    );
    model
}

async fn refused(model: &RoutedModel) -> String {
    match model
        .complete(&invocation("failure-display"), Role::Worker, &work(), &[])
        .await
    {
        Err(RuntimeError::Model { reason }) => reason,
        other => panic!("a refusal was expected: {other:?}"),
    }
}

fn listing_failure() -> ProviderError {
    ProviderError::Http {
        status: 503,
        body: LISTING_FAILURE.into(),
    }
}

fn long_names() -> (String, String) {
    (
        format!("プロファイル-{}", "p".repeat(590)),
        format!("モデル-{}", "m".repeat(290)),
    )
}

// Given: a Claude API-key profile whose model list could not be fetched, or does not list the model
// When: a request is refused for it
// Then: the text names the cause and how to recover, and keeps the words earlier wording had
#[tokio::test]
async fn an_api_key_profile_says_how_to_recover_from_its_verification() {
    let failed = named(
        "profile-0",
        "model-0",
        ProviderTypeConfig::Anthropic,
        Arc::new(EffortRefuser),
        Err(listing_failure()),
    );
    let reason = refused(&failed).await;
    assert!(
        reason.contains(&format!(
            "profile=profile-0 model=model-0: model list could not be fetched (http error (status 503): {LISTING_FAILURE}); kept until the next reload: reload to verify again"
        )),
        "{reason}"
    );

    // A listing that does not hold the model is told apart from one that could not be read.
    let missing = named(
        "profile-0",
        "model-0",
        ProviderTypeConfig::Anthropic,
        Arc::new(EffortRefuser),
        Ok(vec!["another-model".into()]),
    );
    let reason = admission_refusal(&missing).await;
    assert!(
        reason.contains("profile=profile-0 model=model-0: model is not advertised by provider (absent from its fetched model list); check the model id, then reload"),
        "{reason}"
    );
    let other = named(
        "profile-0",
        "model-0",
        ProviderTypeConfig::OpenAi,
        Arc::new(EffortRefuser),
        Ok(vec!["another-model".into()]),
    );
    let reason = admission_refusal(&other).await;
    assert!(
        reason.contains("profile=profile-0 model=model-0: model is not advertised by provider")
            && !reason.contains("absent from its fetched model list"),
        "{reason}"
    );
}

async fn admission_refusal(model: &RoutedModel) -> String {
    match model
        .admit(&invocation("failure-display"), Role::Worker)
        .await
    {
        Err(error) => error.to_string(),
        Ok(_) => panic!("the admission was expected to refuse"),
    }
}

// Given: profiles that are not a Claude API key (the Claude Agent SDK, OpenAI) whose verification
//        failed locally or whose listing lacks the model
// When: a request is refused for them
// Then: the text is exactly what it was, without the API-key wording
#[tokio::test]
async fn other_backends_keep_their_verification_text() {
    for provider_type in [
        ProviderTypeConfig::AnthropicSubscription,
        ProviderTypeConfig::OpenAi,
    ] {
        let local = ProviderError::Request("the Claude Agent SDK bundle is missing".into());
        let expected = format!("profile=profile-0 model=model-0: {local}");
        let failed = named(
            "profile-0",
            "model-0",
            provider_type,
            Arc::new(EffortRefuser),
            Err(local),
        );
        let reason = refused(&failed).await;
        assert!(reason.contains(&expected), "{provider_type:?}: {reason}");
        for api_key_wording in ["model list could not be fetched", "reload to verify again"] {
            assert!(
                !reason.contains(api_key_wording),
                "{provider_type:?}: {reason}"
            );
        }
    }
}

// Given: a profile and a model whose names are far longer than the text allows
// When: the request is refused because of the verification
// Then: a profile that is not a Claude API key gets today's text cut at 500 characters by
//       position, with no label shortened; a Claude API-key profile keeps its whole reason and
//       shortens the labels instead
#[tokio::test]
async fn long_names_cut_the_text_by_position_except_on_an_api_key_profile() {
    let (profile_name, model_id) = long_names();
    for provider_type in [
        ProviderTypeConfig::AnthropicSubscription,
        ProviderTypeConfig::OpenAi,
    ] {
        let local = ProviderError::Request("the Claude Agent SDK bundle is missing".into());
        let expected: String = format!("profile={profile_name} model={model_id}: {local}")
            .chars()
            .take(500)
            .collect();
        let model = named(
            &profile_name,
            &model_id,
            provider_type,
            Arc::new(EffortRefuser),
            Err(local),
        );
        let reason = refused(&model).await;
        assert!(reason.contains(&expected), "{provider_type:?}: {reason}");
        assert!(!reason.contains('…'), "{provider_type:?}: {reason}");
    }

    let model = named(
        &profile_name,
        &model_id,
        ProviderTypeConfig::Anthropic,
        Arc::new(EffortRefuser),
        Err(listing_failure()),
    );
    let reason = refused(&model).await;
    assert!(
        reason.contains(&format!(
            "model list could not be fetched (http error (status 503): {LISTING_FAILURE}); kept until the next reload: reload to verify again"
        )),
        "{reason}"
    );
    assert!(reason.contains('…'), "{reason}");
    assert!(reason.chars().count() <= 500, "{}", reason.chars().count());
}

// Given: a Claude API-key profile with long names whose effort the provider refuses
// When: the request is refused
// Then: the whole reason, including how to continue, reaches the error; the labels give way
#[tokio::test]
async fn a_refused_effort_keeps_its_reason_whole_under_long_names() {
    let (profile_name, model_id) = long_names();
    let model = named(
        &profile_name,
        &model_id,
        ProviderTypeConfig::Anthropic,
        Arc::new(EffortRefuser),
        Ok(vec![model_id.clone()]),
    );
    let reason = refused(&model).await;
    assert!(
        reason.contains("unsupported: effort \"xhigh\" is not supported by this model"),
        "{reason}"
    );
    assert!(reason.chars().count() <= 500, "{}", reason.chars().count());
}
