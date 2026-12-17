use super::*;
use crate::{ProviderCapacity, ReviewBasis, RunId};

pub(super) fn rule(profile: &str) -> config::Config {
    let mut config = config::Config::default();
    config.providers.insert(
        profile.into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: Some(90),
            ..Default::default()
        },
    );
    config
}

/// Two members `profile-0` (can use tools) and `profile-1` (its model is known not to), in one
/// route; `profile-0` has a stop rule.
pub(super) fn reviewer_model(capacity: &ProviderCapacity) -> RoutedModel {
    let (mut model, _) = super::fallback::fixture(vec![None, None]);
    let mut catalog = model.router.catalog().clone();
    for (index, tools) in [(0, true), (1, false)] {
        let mut entry = catalog.get(&format!("model-{index}")).unwrap().clone();
        entry.capabilities.tool_calling = tools;
        catalog.merge_models_dev(vec![entry]);
    }
    let routing = RoutingConfig {
        routes: BTreeMap::from([(
            "worker".into(),
            (0..2)
                .map(|index| RouteCandidateConfig {
                    profile: format!("profile-{index}"),
                    model: None,
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                })
                .collect(),
        )]),
        ..Default::default()
    };
    model.router = Router::new(
        model
            .providers
            .values()
            .map(|provider| provider.profile.clone())
            .collect(),
        &routing,
        catalog,
    )
    .unwrap();
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
    model.verification = tokio::sync::OnceCell::new_with(Some(
        model
            .providers
            .iter()
            .map(|(name, provider)| (name.clone(), Ok(provider.profile.models.clone())))
            .collect(),
    ));
    model.with_capacity(capacity.clone())
}

pub(super) fn review(run: &str) -> AgentInvocationContext {
    AgentInvocationContext {
        run_id: run.into(),
        review_basis: Some(ReviewBasis {
            worker: RunId::new(1),
            models: vec![config::ChainEntryConfig {
                route: "worker".into(),
                ..Default::default()
            }],
        }),
        ..Default::default()
    }
}

// Given: a final-review route [A (tools, stopped), B (no tools, free)] with no status update
// Then: a new Reviewer does not take B, which cannot serve it: it is pinned to A and held back
//       until A is released; with A open it is pinned to A and not held
#[tokio::test]
async fn a_new_reviewer_never_takes_a_member_that_cannot_serve_it_because_the_capable_one_is_stopped()
 {
    let capacity = ProviderCapacity::from_config(&rule("profile-0"));
    let model = reviewer_model(&capacity);
    let (version, _) = capacity.applied_stop_profiles();
    assert!(capacity.replace_quota_stops(
        version,
        [("profile-0".to_owned(), "quota 92% ≥ 90%".to_owned())].into()
    ));

    model
        .admit(&review("stopped"), Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(model.route_pins("stopped")[0].position, 0);
    let hold = model
        .initial_quota_hold(&review("stopped"), Role::Reviewer)
        .expect("the pinned member is stopped");
    assert_eq!(hold.profile(), "profile-0");
    assert_eq!(hold.reason(), "quota 92% ≥ 90%");

    let (version, _) = capacity.applied_stop_profiles();
    assert!(capacity.replace_quota_stops(version, BTreeMap::new()));
    assert!(
        model
            .initial_quota_hold(&review("stopped"), Role::Reviewer)
            .is_none()
    );
    model.admit(&review("open"), Role::Reviewer).await.unwrap();
    assert_eq!(model.route_pins("open")[0].position, 0);
}

// Given: a stopped Claude subscription profile
// When: the same configuration is applied with the Agent SDK as its backend
// Then: the stop is dropped: the host no longer reads its quota, so nothing could release it
#[test]
fn a_profile_that_stops_being_read_is_released_when_its_configuration_is_applied() {
    let subscription = |backend| {
        let mut config = config::Config::default();
        config.providers.insert(
            "claude".into(),
            config::ProviderProfileConfig {
                provider_type: config::ProviderTypeConfig::AnthropicSubscription,
                backend: Some(backend),
                stop_at_quota_used_percent: Some(90),
                ..Default::default()
            },
        );
        config
    };
    let sdk = config::ProviderBackendConfig::AgentSdk {
        offline_mock: None,
        live: None,
        max_resident_sessions: None,
    };
    let capacity =
        ProviderCapacity::from_config(&subscription(config::ProviderBackendConfig::Native));
    let (version, _) = capacity.applied_stop_profiles();
    assert!(capacity.replace_quota_stops(version, [("claude".to_owned(), "x".to_owned())].into()));
    capacity.apply_config(&subscription(config::ProviderBackendConfig::Native));
    assert!(
        capacity.quota_stop("claude").is_some(),
        "an unchanged source keeps its stop"
    );
    capacity.apply_config(&subscription(sdk));
    assert_eq!(capacity.quota_stop("claude"), None);
}

// Given: a Reviewer pinned to the stopped member A of a route [A, B]
// When: a reload takes A out of the route, and separately when the same route is applied again
// Then: while A is in the route the run is held on it and is not refused; once it is out the
//       run has no hold on A any more and is refused with the reason, so it does not wait on a
//       profile it no longer uses
#[tokio::test]
async fn a_run_pinned_to_a_member_a_reload_removed_is_refused_instead_of_held() {
    let capacity = ProviderCapacity::from_config(&rule("profile-0"));
    let mut model = reviewer_model(&capacity);
    let (version, _) = capacity.applied_stop_profiles();
    assert!(capacity.replace_quota_stops(
        version,
        [("profile-0".to_owned(), "quota 92% ≥ 90%".to_owned())].into()
    ));
    model.admit(&review("run"), Role::Reviewer).await.unwrap();
    assert!(
        model
            .initial_quota_hold(&review("run"), Role::Reviewer)
            .is_some()
    );
    assert!(
        model
            .initial_pin_refusal(&review("run"), Role::Reviewer)
            .is_none(),
        "a pin that is still in the route is never refused"
    );

    let only_b = RoutingConfig {
        routes: BTreeMap::from([(
            "worker".into(),
            vec![RouteCandidateConfig {
                profile: "profile-1".into(),
                model: None,
                auto: false,
                daybreak: Default::default(),
                speed: Default::default(),
            }],
        )]),
        ..Default::default()
    };
    model.router = Router::new(
        model
            .providers
            .values()
            .map(|provider| provider.profile.clone())
            .collect(),
        &only_b,
        model.router.catalog().clone(),
    )
    .unwrap();
    model.tool_router = model.router.clone();
    assert!(
        model
            .initial_quota_hold(&review("run"), Role::Reviewer)
            .is_none(),
        "no wait on a profile that left the route"
    );
    let refusal = model
        .initial_pin_refusal(&review("run"), Role::Reviewer)
        .expect("the pin left the route");
    assert!(
        refusal.to_string().contains("no longer in its route"),
        "{refusal}"
    );
}
