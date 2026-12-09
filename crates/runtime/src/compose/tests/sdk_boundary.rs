use providers::sdk_boundary::{BoundaryFact, RestartFact, SdkBoundary};

use super::fallback::fixture;
use super::*;

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

fn sdk_backend() -> config::ProviderBackendConfig {
    config::ProviderBackendConfig::AgentSdk {
        offline_mock: Some(config::types::AgentSdkOfflineMock {
            bundle: "/nix/store/absent-bridge".into(),
            address: "127.0.0.1:9".parse().unwrap(),
            ca_file: "/ca.pem".into(),
        }),
        live: None,
        max_resident_sessions: None,
    }
}

fn on_sdk(model: &mut RoutedModel, profile: &str) {
    model.providers.get_mut(profile).unwrap().profile.backend = Some(sdk_backend());
}

fn cold() -> BoundaryFact {
    BoundaryFact::Cold(RestartFact::default())
}

fn declared(run: &str, facts: Vec<BoundaryFact>) -> SdkBoundary {
    SdkBoundary::new("b-1", run, facts).unwrap()
}

async fn complete_with(
    model: &RoutedModel,
    run_id: &str,
    boundary: &SdkBoundary,
    purpose: event_bus::RequestPurpose,
) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(
            &AgentInvocationContext {
                run_id: run_id.to_string(),
                purpose,
                sdk_boundary: Some(boundary.clone()),
                ..Default::default()
            },
            Role::Worker,
            &[Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "work".to_string(),
                }],
            }],
            &[],
        )
        .await
}

fn carried(requests: &Requests, index: usize) -> Option<String> {
    requests.lock().unwrap()[index]
        .sdk_boundary
        .as_ref()
        .map(|boundary| boundary.id().to_owned())
}

// Given: a boundary declared for the run and a member on the SDK backend
// When: the run's request is made
// Then: that request carries it and the boundary is used up
#[tokio::test]
async fn the_request_to_an_sdk_member_carries_the_boundary() {
    let (mut model, requests) = fixture(vec![None]);
    on_sdk(&mut model, "profile-0");
    let boundary = declared("run-1", vec![cold()]);
    complete_with(&model, "run-1", &boundary, Default::default())
        .await
        .unwrap();
    assert_eq!(carried(&requests[0], 0).as_deref(), Some("b-1"));
    assert!(boundary.attempted());
}

// Given: the same boundary, but the member is not on the SDK backend
// When: the request is made
// Then: nothing reaches that provider, and the boundary is spent for the next attempt
#[tokio::test]
async fn a_non_sdk_member_never_sees_it_and_spends_it() {
    let (model, requests) = fixture(vec![None]);
    let boundary = declared("run-1", vec![cold()]);
    complete_with(&model, "run-1", &boundary, Default::default())
        .await
        .unwrap();
    assert_eq!(carried(&requests[0], 0), None);
    assert!(boundary.attempted());
    assert!(boundary.offer("run-1", "any", true).is_none());
}

// Given: a first attempt that fails and falls back to a second SDK member
// When: the fallback request is made
// Then: only the failed first attempt carried the boundary
#[tokio::test]
async fn a_fallback_after_a_failed_attempt_carries_nothing() {
    let (mut model, requests) = fixture(vec![Some(ProviderError::Timeout), None]);
    on_sdk(&mut model, "profile-0");
    on_sdk(&mut model, "profile-1");
    let boundary = declared("run-1", vec![cold()]);
    complete_with(&model, "run-1", &boundary, Default::default())
        .await
        .unwrap();
    assert_eq!(carried(&requests[0], 0).as_deref(), Some("b-1"));
    assert_eq!(carried(&requests[1], 0), None);
}

// Given: a boundary declared for another member, another run, or used by an earlier request
// When: the request is made on the SDK backend
// Then: it carries nothing
#[tokio::test]
async fn another_member_another_run_or_a_later_request_carries_nothing() {
    let member = crate::cache_boot::member_identity(&routing::member_key(
        "profile-0",
        "model-0",
        Default::default(),
    ));
    let (mut model, requests) = fixture(vec![None]);
    on_sdk(&mut model, "profile-0");
    let to_other = declared("run-1", vec![BoundaryFact::Member { to: "other".into() }]);
    let to_here = declared("run-1", vec![BoundaryFact::Member { to: member }]);
    let other_run = declared("run-2", vec![cold()]);
    for boundary in [&to_other, &to_here, &other_run, &to_here] {
        complete_with(&model, "run-1", boundary, Default::default())
            .await
            .unwrap();
    }
    let seen = requests[0].lock().unwrap();
    let carried: Vec<_> = seen.iter().map(|r| r.sdk_boundary.is_some()).collect();
    assert_eq!(carried, [false, true, false, false]);
}

// Given: a request that is not a run's own inference
// When: it is made with a boundary in the invocation
// Then: it carries nothing and leaves the boundary for the run's own request
#[tokio::test]
async fn only_the_runs_own_inference_is_offered_the_boundary() {
    let (mut model, requests) = fixture(vec![None]);
    on_sdk(&mut model, "profile-0");
    let boundary = declared("run-1", vec![cold()]);
    complete_with(
        &model,
        "run-1",
        &boundary,
        event_bus::RequestPurpose::Compaction,
    )
    .await
    .unwrap();
    assert_eq!(carried(&requests[0], 0), None);
    assert!(!boundary.attempted());
}

// Given: a request that carries a boundary and is recorded for a later restart
// When: the recorded provider input is read
// Then: it holds no boundary and is otherwise the request that was sent
#[tokio::test]
async fn the_recorded_provider_input_keeps_no_boundary() {
    let (mut model, requests) = fixture(vec![None]);
    on_sdk(&mut model, "profile-0");
    let boundary = declared("run-1", vec![cold()]);
    complete_with(&model, "run-1", &boundary, Default::default())
        .await
        .unwrap();
    let recorded = model.checkpoint_provider_input("run-1").unwrap().request;
    assert!(recorded.sdk_boundary.is_none());
    let mut sent = requests[0].lock().unwrap()[0].clone();
    assert!(sent.sdk_boundary.is_some());
    sent.sdk_boundary = None;
    assert_eq!(recorded, sent);
}
