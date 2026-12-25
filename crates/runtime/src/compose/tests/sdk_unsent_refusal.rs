//! What a main call remembers of its final refusal of the reasoning effort (ADR 0048): only a
//! refusal made before anything of the call could have been written to an SDK session, and only
//! when the effort alone explains it. Nothing else a call ends in is such a refusal.

use providers::ProviderError;

use super::fallback::fixture_with_efforts;
use super::generation_refusal::{RefusingClient, accepting, install, same_profile};
use super::sdk_recovery::{invocation, on_sdk, route, verified, work};
use super::*;
use crate::{MainCall, SdkFirstRequest};

const EFFORT: &str = "this effort is not supported";
const CAPABILITY: &str = "Claude Agent SDK backend: reasoning effort \"high\" is not supported";

fn capability_refused() -> ProviderError {
    ProviderError::CapabilityRefused {
        detail: CAPABILITY.into(),
    }
}

/// The SDK member `profile-0`, named by the run together with the effort `high`: no chain.
fn chain() -> RoutedModel {
    let (mut model, _) = fixture_with_efforts(vec![None, None], &[None, None]);
    on_sdk(&mut model, "profile-0");
    verified(&mut model);
    model
}

fn explicit() -> AgentInvocationContext {
    AgentInvocationContext {
        model_preference: Some(crate::ModelPreference {
            profile: "profile-0".into(),
            model: None,
            reasoning_effort: Some("high".into()),
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..invocation("run")
    }
}

async fn complete(
    model: &RoutedModel,
    first: Option<&SdkFirstRequest>,
) -> (Result<ChatResponse, RuntimeError>, MainCall) {
    complete_as(model, &explicit(), first).await
}

async fn complete_as(
    model: &RoutedModel,
    invocation: &AgentInvocationContext,
    first: Option<&SdkFirstRequest>,
) -> (Result<ChatResponse, RuntimeError>, MainCall) {
    let call = MainCall::default();
    let bus = EventBus::new(16);
    let result = model
        .complete_streaming_with_replay_reserved(
            invocation,
            Role::Worker,
            &work(),
            &[],
            &bus,
            &crate::ResponsesReplayState::default(),
            None,
            first,
            &call,
        )
        .await;
    (result, call)
}

fn effort_only(request: &ChatRequest) -> Option<String> {
    request.reasoning_effort.as_ref().map(|_| EFFORT.to_owned())
}

// Given: the SDK member refuses an effort before anything is sent, and the same settings without
//        the effort are accepted
// When: the call is made
// Then: it ends with the member's refusal and remembers it as an unsent refusal of the effort
#[tokio::test]
async fn a_refusal_of_the_effort_alone_before_the_send_is_remembered() {
    let mut model = chain();
    let a = RefusingClient::build(effort_only, vec![], None, false);
    install(&mut model, "profile-0", &a);

    let (result, call) = complete(&model, None).await;

    assert!(
        matches!(result, Err(RuntimeError::Model { .. })),
        "{result:?}"
    );
    assert!(a.untouched());
    assert!(call.unsent_refusal());
}

// Given: a refusal the effort does not explain: the member refuses the settings with the effort
//        and without it (a temperature or an output limit it cannot honour)
// When: the call is made
// Then: it ends as before and remembers nothing, whatever else the call carries
#[tokio::test]
async fn a_refusal_the_effort_does_not_explain_is_not_remembered() {
    let mut model = chain();
    let a = RefusingClient::build(
        |_| Some("a setting the member cannot honour".to_owned()),
        vec![],
        None,
        false,
    );
    install(&mut model, "profile-0", &a);

    let (result, call) = complete(&model, None).await;

    assert!(
        matches!(result, Err(RuntimeError::Model { .. })),
        "{result:?}"
    );
    assert!(a.untouched());
    assert!(!call.unsent_refusal());
}

// Given: an API-key member (not the SDK backend) that refuses the effort
// When: the call is made
// Then: nothing is remembered: the record is about the SDK backend's session
#[tokio::test]
async fn a_refusal_by_another_backend_is_not_remembered() {
    let (mut model, _) = fixture_with_efforts(vec![None, None], &[None, None]);
    verified(&mut model);
    let a = RefusingClient::build(effort_only, vec![], None, false);
    install(&mut model, "profile-0", &a);

    let (result, call) = complete(&model, None).await;

    assert!(
        matches!(result, Err(RuntimeError::Model { .. })),
        "{result:?}"
    );
    assert!(!call.unsent_refusal());
}

// Given: the SDK session of the member refuses the effort after the call was sent to it
// When: the call is made
// Then: it is the call's final refusal, made once, and it is remembered
#[tokio::test]
async fn a_capability_refusal_is_final_and_remembered() {
    let mut model = chain();
    let a = accepting(vec![Err(capability_refused())]);
    install(&mut model, "profile-0", &a);

    let (result, call) = complete(&model, None).await;

    let reason = match result {
        Err(RuntimeError::Model { reason }) => reason,
        other => panic!("a model error was expected: {other:?}"),
    };
    assert!(reason.contains(CAPABILITY), "{reason}");
    assert_eq!(a.sent(), 1);
    assert!(call.unsent_refusal());
}

// Given: a chain of two models of one profile: the first fails after it was sent to (a failure
//        another member may answer), and the second's session then refuses the effort
// When: the call is made
// Then: the earlier attempt may have written something, so nothing is remembered
#[tokio::test]
async fn a_refusal_after_an_attempt_that_may_have_sent_is_not_remembered() {
    let mut model = same_profile();
    on_sdk(&mut model, "profile-0");
    let a = accepting(vec![Err(ProviderError::Timeout), Err(capability_refused())]);
    install(&mut model, "profile-0", &a);

    let (result, call) = complete_as(&model, &invocation("run"), None).await;

    assert!(
        matches!(result, Err(RuntimeError::Model { .. })),
        "{result:?}"
    );
    assert_eq!(a.sent(), 2);
    assert!(!call.unsent_refusal());
}

// Given: the first request of a recovered boundary, prepared for the member
// When: the session refuses the effort
// Then: the refusal is the member's and is shown, but it is not remembered: the recovery's
//       first request is never a proof that nothing of the run was sent
#[tokio::test]
async fn the_refusal_of_a_recovered_first_request_is_not_remembered() {
    let (mut model, requests) = fixture_with_efforts(vec![None, None], &[None, None]);
    on_sdk(&mut model, "profile-0");
    on_sdk(&mut model, "profile-1");
    verified(&mut model);
    model
        .admit(&invocation("run-0"), Role::Worker)
        .await
        .unwrap();
    model
        .complete(&invocation("run-0"), Role::Worker, &work(), &[])
        .await
        .unwrap();
    let sent = requests[0].lock().unwrap()[0].clone();
    let first = SdkFirstRequest::of(&route(0), config::EditToolConfig::Edit, &sent);
    let first = SdkFirstRequest {
        edit_tool: model.route_edit_tool("profile-0", "model-0").unwrap(),
        ..first
    };
    model.admit(&invocation("run"), Role::Worker).await.unwrap();
    let a = accepting(vec![Err(capability_refused())]);
    install(&mut model, "profile-0", &a);

    let (result, call) = complete_as(&model, &invocation("run"), Some(&first)).await;

    assert!(
        matches!(result, Err(RuntimeError::Model { .. })),
        "{result:?}"
    );
    assert_eq!(a.sent(), 1);
    assert!(!call.unsent_refusal());
}

// Given: the single request that releases a held SDK rejection, to a member whose session then
//        refuses the effort
// When: it is made
// Then: the refusal ends it, but it is not remembered: the session was written to before
#[tokio::test]
async fn the_refusal_of_a_release_is_not_remembered() {
    let mut model = chain();
    let a = accepting(vec![Err(capability_refused())]);
    install(&mut model, "profile-0", &a);
    let held = providers::provider::claude_agent_sdk::HeldTarget {
        profile: "profile-0".into(),
        model: "model-0".into(),
    };
    let call = MainCall::default();

    let result = model
        .complete_request_attempts(
            &explicit(),
            Role::Worker,
            &work(),
            &[],
            None,
            None,
            None,
            None,
            None,
            Some(&held),
            None,
            Some(&call),
        )
        .await;

    assert!(
        matches!(result, Err(RuntimeError::Model { .. })),
        "{result:?}"
    );
    assert_eq!(a.sent(), 1);
    assert!(!call.unsent_refusal());
}

// Given: a role chain [A, B] whose pinned member A is on the SDK backend and whose launched
//        session refuses the effort
// When: the call is made
// Then: the run ends with A's refusal: B was not sent to, nothing moved (the pin is A's, no
//       fallback event), and the refusal is remembered for the run
#[tokio::test]
async fn a_capability_refusal_in_a_chain_ends_the_run_without_a_fallback() {
    let (mut model, _) = fixture_with_efforts(vec![None, None], &[Some("high"), None]);
    on_sdk(&mut model, "profile-0");
    verified(&mut model);
    model.restore_route_pins("run", &[super::generation_refusal::pin(0)]);
    let a = accepting(vec![Err(capability_refused())]);
    let b = accepting(vec![]);
    install(&mut model, "profile-0", &a);
    install(&mut model, "profile-1", &b);
    let mut rx = super::generation_refusal::watch(&mut model);

    let (result, call) = complete_as(&model, &invocation("run"), None).await;

    let reason = match result {
        Err(RuntimeError::Model { reason }) => reason,
        other => panic!("a model error, not a switch, was expected: {other:?}"),
    };
    assert!(reason.contains(CAPABILITY), "{reason}");
    assert_eq!((a.sent(), b.sent()), (1, 0));
    assert!(b.untouched());
    assert!(call.unsent_refusal());
    assert!(
        super::generation_refusal::observe(&mut rx)
            .fallbacks
            .is_empty()
    );
    let pins: Vec<_> = model
        .route_pins("run")
        .into_iter()
        .filter(|record| record.chain == "worker")
        .collect();
    assert_eq!(pins, [super::generation_refusal::pin(0)]);
}
