//! A member of a role chain whose client cannot serve here (its backend is not set up, or it
//! stands in for a client that could not be built) is passed by before anything is offered, scoped
//! or sent to it, with the reason shown. Only a role-chain request does: a named member, a final
//! review, an escalation review and the release of a held rejection keep refusing, and a failure
//! after the send never moves on. A run is refused at admission only when no member can serve.

use config::SubscriptionBackend::AgentSdk;
use event_bus::{DiagnosticSeverity, ProviderFailureKind};
use routing::factory::SubscriptionClients;

use super::fallback::fixture;
use super::generation_refusal::{
    Observed, capture_logs, observe, pin, reason_of, row_text, send, switch_to, watch,
};
use super::sdk_recovery::{invocation, work};
use super::setup_required::{pinned, preference, refused, review, stop_rule};
use super::*;
use crate::ProviderCapacity;

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

const PASSED_BY_LOG: &str = "passed by before sending";

/// What a member of a chain is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Healthy,
    /// A Claude subscription profile whose SDK is not set up (the real stand-in client).
    NotSetUp,
    /// A Claude subscription profile whose SDK client could not be built (the real stand-in).
    BuildFailed,
}

pub(super) const BUILD_FAILED: &str =
    "the Claude Agent SDK backend is unavailable: the bundle is missing";

/// The reason `profile-{index}` gives when it is not set up.
pub(super) fn not_set_up(index: usize) -> String {
    event_bus::setup_required::sdk_not_set_up(&format!("profile-{index}"))
}

const CAPABILITIES: ProviderCapabilities = ProviderCapabilities {
    streaming: false,
    tool_use: true,
    reasoning: false,
};

/// A chain `[profile-0, ..]` of the given kinds in one pool; the healthy ones record what they
/// receive, in order.
pub(super) fn chain(kinds: &[Kind]) -> (RoutedModel, Vec<Requests>) {
    build(kinds, vec![None; kinds.len()], None, None)
}

/// [`chain`], with the first members' `errors` (the failure of a send), the pools it is split into
/// (`layout`, in order, of the member positions) and the capacity of the providers.
pub(super) fn build(
    kinds: &[Kind],
    errors: Vec<Option<ProviderError>>,
    layout: Option<&[&[usize]]>,
    capacity: Option<&ProviderCapacity>,
) -> (RoutedModel, Vec<Requests>) {
    let (mut model, requests) = fixture(errors);
    for (index, kind) in kinds.iter().enumerate() {
        let name = format!("profile-{index}");
        let provider = model.providers.get_mut(&name).unwrap();
        let models = provider.profile.models.clone();
        let client: Arc<dyn ProviderClient> = match kind {
            Kind::Healthy => continue,
            Kind::NotSetUp => Arc::new(routing::UnavailableClient::not_set_up(
                not_set_up(index),
                models,
                CAPABILITIES,
            )),
            Kind::BuildFailed => Arc::new(routing::UnavailableClient::new(
                BUILD_FAILED.to_owned(),
                models,
                CAPABILITIES,
            )),
        };
        provider.profile.provider_type = ProviderType::AnthropicSubscription;
        provider.profile.new_run_backend = Some(AgentSdk);
        provider.subscription = Some(SubscriptionClients {
            sdk: Arc::clone(&client),
        });
        provider.client = client;
    }
    model.verification = tokio::sync::OnceCell::new_with(Some(
        model
            .providers
            .iter()
            .map(|(name, provider)| (name.clone(), Ok(provider.profile.models.clone())))
            .collect(),
    ));
    if let Some(layout) = layout {
        split_pools(&mut model, layout);
    }
    let model = match capacity {
        Some(capacity) => model.with_capacity(capacity.clone()),
        None => model,
    };
    (model, requests)
}

/// Rebuilds the worker's chain as one pool (a chain entry) per element of `layout`, each holding
/// the members at those positions in order.
fn split_pools(model: &mut RoutedModel, layout: &[&[usize]]) {
    let profiles: Vec<_> = model
        .providers
        .values()
        .map(|provider| provider.profile.clone())
        .collect();
    model.agents.worker.base.models = (0..layout.len())
        .map(|pool| config::ChainEntryConfig {
            when_unavailable: Default::default(),
            preset: None,
            route: format!("pool-{pool}"),
            reasoning_effort: None,
        })
        .collect();
    let routes = layout
        .iter()
        .enumerate()
        .map(|(pool, members)| {
            (
                format!("pool-{pool}"),
                members
                    .iter()
                    .map(|index| RouteCandidateConfig {
                        profile: format!("profile-{index}"),
                        model: None,
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    })
                    .collect(),
            )
        })
        .collect();
    model.router = Router::new(
        profiles,
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes,
        },
        model.router.catalog().clone(),
    )
    .unwrap();
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
}

/// How many requests each healthy member received.
fn counts(requests: &[Requests]) -> Vec<usize> {
    requests
        .iter()
        .map(|requests| requests.lock().unwrap().len())
        .collect()
}

/// The warnings of an unavailable provider the run's events carry.
pub(super) fn warnings(seen: &Observed) -> Vec<&event_bus::DiagnosticEvent> {
    seen.diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.severity == DiagnosticSeverity::Warning
                && diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE
        })
        .collect()
}

/// Asserts that `seen` shows exactly one move from `from` to `to`, with the member's reason
/// everywhere a reader looks: the event, the transcript row and the warning.
pub(super) fn assert_passed_by(seen: &Observed, from: usize, to: usize, reason: &str) {
    let [(from_member, to_member, failure, detail)] = seen.fallbacks.as_slice() else {
        panic!("one fallback expected: {:?}", seen.fallbacks);
    };
    let (expected_from, expected_to) = (
        format!("profile-{from}/model-{from}"),
        format!("profile-{to}/model-{to}"),
    );
    assert_eq!(
        (from_member, to_member, *failure),
        (&expected_from, &expected_to, ProviderFailureKind::Other)
    );
    assert_eq!(detail.as_deref(), Some(reason));
    assert_eq!(
        row_text(&seen.fallback_events[0]),
        format!(
            "Switched from {expected_from} to {expected_to} after unclassified failure: {reason}"
        )
    );
    let warnings = warnings(seen);
    let [warning] = warnings.as_slice() else {
        panic!("one warning expected: {:?}", seen.diagnostics);
    };
    assert!(
        warning
            .detail
            .starts_with(&format!("profile=profile-{from} model=model-{from}: "))
            && warning.detail.contains(reason),
        "{}",
        warning.detail
    );
}

/// Asks as the run's loop does: after a model switch the next request is made, and the number
/// of switches is returned with the result.
async fn answer(model: &RoutedModel, run: &str) -> (Result<ChatResponse, RuntimeError>, usize) {
    let mut switches = 0;
    loop {
        match send(model, run).await {
            Err(RuntimeError::ModelSwitch { .. }) if switches < 3 => switches += 1,
            result => return (result, switches),
        }
    }
}

async fn complete_with(
    model: &RoutedModel,
    invocation: &AgentInvocationContext,
    role: Role,
) -> Result<ChatResponse, RuntimeError> {
    model.complete(invocation, role, &work(), &[]).await
}

// Given: a new run whose head is not set up, and one whose head stands in for a client that could
//        not be built, with healthy members behind
// When: the run is admitted and asks for its first completion
// Then: the head receives nothing, the run is answered by the member behind it and pinned to it,
//       and the move is shown once with the head's reason: the fallback event, the transcript row,
//       one warning and one log line
#[tokio::test]
async fn a_member_says_why_a_new_run_could_not_use_it() {
    let (model, requests) = chain(&[Kind::Healthy, Kind::NotSetUp, Kind::BuildFailed]);

    assert_eq!(model.new_run_local_problem("profile-0"), None);
    assert_eq!(
        model.new_run_local_problem("profile-1"),
        Some(not_set_up(1))
    );
    assert_eq!(
        model.new_run_local_problem("profile-2"),
        Some(BUILD_FAILED.to_owned())
    );
    assert_eq!(model.new_run_local_problem("not-a-profile"), None);
    assert_eq!(counts(&requests), [0, 0, 0]);
}

#[tokio::test]
async fn a_head_that_cannot_serve_here_is_passed_by_before_anything_is_sent() {
    for (kind, reason) in [
        (Kind::NotSetUp, not_set_up(0)),
        (Kind::BuildFailed, BUILD_FAILED.to_owned()),
    ] {
        let (logs, _guard) = capture_logs();
        let (mut model, requests) = chain(&[kind, Kind::Healthy, Kind::Healthy]);
        let mut rx = watch(&mut model);
        model.pin_new_run_backends("run");
        model.admit(&invocation("run"), Role::Worker).await.unwrap();

        // The admission chose the head, so the run is moved by the ordinary model switch.
        assert_eq!(answer(&model, "run").await, (Ok(response()), 1), "{kind:?}");

        assert_eq!(counts(&requests)[1..], [1, 0], "{kind:?}");
        assert_eq!(pinned(&model, "run"), Some(1), "{kind:?}");
        let seen = observe(&mut rx);
        assert_passed_by(&seen, 0, 1, &reason);
        assert_eq!(logs.lines_with(PASSED_BY_LOG).len(), 1, "{kind:?}");
    }
}

// Given: a run pinned to its head, which cannot serve here (not set up, or a stand-in client)
// When: it asks for a completion, and again after the switch
// Then: nothing reaches the head, the run is switched to the next member by the ordinary model
//       switch (the pin moves and the reason is the one the loop shows), and the next member then
//       answers
#[tokio::test]
async fn a_pinned_head_that_cannot_serve_here_is_left_by_a_model_switch() {
    for kind in [Kind::NotSetUp, Kind::BuildFailed] {
        let (mut model, requests) = chain(&[kind, Kind::Healthy, Kind::Healthy]);
        let mut rx = watch(&mut model);
        model.restore_route_pins("run", &[pin(0)]);

        let switched = send(&model, "run").await;

        assert_eq!(
            switched,
            Err(switch_to(
                1,
                Some("profile=profile-0 model=model-0: provider unavailable")
            )),
            "{kind:?}"
        );
        assert_eq!(counts(&requests)[1..], [0, 0], "{kind:?}");
        let chain_pins: Vec<_> = model
            .route_pins("run")
            .into_iter()
            .filter(|record| record.chain == "worker")
            .collect();
        assert_eq!(chain_pins, [pin(1)], "{kind:?}");

        assert_eq!(send(&model, "run").await, Ok(response()), "{kind:?}");
        assert_eq!(counts(&requests)[1..], [1, 0], "{kind:?}");
        let reason = if kind == Kind::NotSetUp {
            not_set_up(0)
        } else {
            BUILD_FAILED.to_owned()
        };
        assert_passed_by(&observe(&mut rx), 0, 1, &reason);
    }
}

// Given: a head that cannot serve here, and requests that are not an agent's turn: a user
//        simulation, a judgement, a title and a routing question (none belongs to a run)
// When: each is made
// Then: each is answered by the member behind the head, the move shown once
#[tokio::test]
async fn auxiliary_requests_pass_a_head_that_cannot_serve_here() {
    use event_bus::RequestPurpose::{Judging, Routing, Title, UserSimulation};
    for purpose in [UserSimulation, Judging, Title, Routing] {
        for kind in [Kind::NotSetUp, Kind::BuildFailed] {
            let (mut model, requests) = chain(&[kind, Kind::Healthy, Kind::Healthy]);
            let mut rx = watch(&mut model);
            let context = AgentInvocationContext {
                purpose,
                ..invocation("aux")
            };

            let result = complete_with(&model, &context, Role::Worker).await;

            assert_eq!(result, Ok(response()), "{purpose:?} {kind:?}");
            assert_eq!(counts(&requests)[1..], [1, 0], "{purpose:?} {kind:?}");
            let reason = if kind == Kind::NotSetUp {
                not_set_up(0)
            } else {
                BUILD_FAILED.to_owned()
            };
            assert_passed_by(&observe(&mut rx), 0, 1, &reason);
        }
    }
}

// Given: a head that cannot serve here, and the same head chosen by name
// When: the run asks for a completion
// Then: the named head is not passed by: a head that is not set up is refused with the typed
//       refusal, and a stand-in client fails with its reason; nothing else was sent and no
//       fallback is shown
#[tokio::test]
async fn a_named_member_that_cannot_serve_here_is_not_passed_by() {
    for kind in [Kind::NotSetUp, Kind::BuildFailed] {
        let (mut model, requests) = chain(&[kind, Kind::Healthy, Kind::Healthy]);
        let mut rx = watch(&mut model);
        let named = AgentInvocationContext {
            model_preference: preference("profile-0"),
            ..invocation("named")
        };

        let result = complete_with(&model, &named, Role::Worker).await;

        match kind {
            Kind::NotSetUp => assert_eq!(refused(&result.unwrap_err()), "profile-0"),
            _ => assert!(reason_of(result).contains(BUILD_FAILED)),
        }
        assert_eq!(counts(&requests)[1..], [0, 0], "{kind:?}");
        let seen = observe(&mut rx);
        assert!(seen.fallbacks.is_empty(), "{kind:?}");
        assert!(warnings(&seen).is_empty(), "{kind:?}");
    }
}

// Given: a head that is not set up, with healthy members behind
// When: a final review and an escalation review ask for a completion
// Then: both are refused with the typed refusal naming the head; nothing is sent anywhere and no
//       fallback is shown
#[tokio::test]
async fn reviews_are_not_passed_by_a_member_that_is_not_set_up() {
    let escalation = AgentInvocationContext {
        purpose: event_bus::RequestPurpose::EscalationReview,
        ..invocation("escalation")
    };
    for (context, role) in [
        (review("review"), Role::Reviewer),
        (escalation, Role::Worker),
    ] {
        let (mut model, requests) = chain(&[Kind::NotSetUp, Kind::Healthy, Kind::Healthy]);
        let mut rx = watch(&mut model);

        let result = complete_with(&model, &context, role).await;

        assert_eq!(refused(&result.unwrap_err()), "profile-0");
        assert_eq!(counts(&requests)[1..], [0, 0]);
        assert!(observe(&mut rx).fallbacks.is_empty());
    }
}

// Given: a head that fails after the send with an error that does not move a run on (a request
//        error), with a member behind it that is not set up and a healthy one after that
// When: the run asks for a completion
// Then: it ends with the head's failure: nothing moves on after a send, so the member behind is
//       not judged, no move is shown and nothing else is sent
#[tokio::test]
async fn a_failure_after_the_send_never_moves_on_to_the_next_member() {
    let failure = ProviderError::Request("the request failed".into());
    let (mut model, requests) = build(
        &[Kind::Healthy, Kind::NotSetUp, Kind::Healthy],
        vec![Some(failure.clone()), None, None],
        None,
        None,
    );
    let mut rx = watch(&mut model);

    let reason = reason_of(send(&model, "run").await);

    assert!(reason.contains("the request failed"), "{reason}");
    assert_eq!(counts(&requests)[0], 1);
    assert_eq!(counts(&requests)[2], 0);
    let seen = observe(&mut rx);
    assert!(seen.fallbacks.is_empty() && warnings(&seen).is_empty());
}

// Given: a chain in which every member is not set up; one in which they are not usable for
//        different reasons; and one of stand-ins that could not be built
// When: the run asks for a completion
// Then: all are passed by in scan order and nothing is sent: when every reason is "not set up"
//       the run ends with the typed refusal of the first member (the user has to act), otherwise
//       with every reason listed, the last move shown as an error
#[tokio::test]
async fn a_chain_with_no_member_that_can_serve_ends_with_the_reasons() {
    let list = |parts: &[(usize, String)]| {
        parts
            .iter()
            .map(|(index, reason)| format!("profile=profile-{index} model=model-{index}: {reason}"))
            .collect::<Vec<_>>()
            .join("; fell back to ")
    };
    let all_set_up = [Kind::NotSetUp; 3];
    let (mut model, requests) = chain(&all_set_up);
    let mut rx = watch(&mut model);
    let error = send(&model, "all").await.unwrap_err();
    assert_eq!(refused(&error), "profile-0");
    assert!(requests.iter().all(|r| r.lock().unwrap().is_empty()));
    let severities: Vec<_> = observe(&mut rx)
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.severity)
        .collect();
    assert_eq!(
        severities,
        [
            DiagnosticSeverity::Warning,
            DiagnosticSeverity::Warning,
            DiagnosticSeverity::Error
        ]
    );

    for (kinds, parts) in [
        (
            [Kind::NotSetUp, Kind::BuildFailed, Kind::NotSetUp],
            [
                (0, not_set_up(0)),
                (1, BUILD_FAILED.to_owned()),
                (2, not_set_up(2)),
            ],
        ),
        (
            [Kind::BuildFailed; 3],
            [
                (0, BUILD_FAILED.to_owned()),
                (1, BUILD_FAILED.to_owned()),
                (2, BUILD_FAILED.to_owned()),
            ],
        ),
    ] {
        let (model, requests) = chain(&kinds);
        let reason = reason_of(send(&model, "mixed").await);
        assert_eq!(reason, list(&parts), "{kinds:?}");
        assert!(requests.iter().all(|r| r.lock().unwrap().is_empty()));
    }
}

// Given: the single request that releases a held SDK rejection, addressed to the held head of a
//        chain, which is not set up or stands in for a client that could not be built
// When: it is made
// Then: it ends at once: a head that is not set up with the typed refusal, a stand-in with its
//       reason; the member behind is neither judged nor sent anything and no move is shown
#[tokio::test]
async fn a_release_is_not_passed_by_a_head_that_cannot_serve_here() {
    for kind in [Kind::NotSetUp, Kind::BuildFailed] {
        let (mut model, requests) = chain(&[kind, Kind::Healthy, Kind::Healthy]);
        let mut rx = watch(&mut model);
        model.restore_route_pins("run", &[pin(0)]);
        let held = providers::provider::claude_agent_sdk::HeldTarget {
            profile: "profile-0".into(),
            model: "model-0".into(),
        };

        let result = model
            .complete_request_attempts(
                &invocation("run"),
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
                None,
            )
            .await;

        match kind {
            Kind::NotSetUp => assert_eq!(refused(&result.unwrap_err()), "profile-0"),
            _ => assert!(result.is_err(), "{result:?}"),
        }
        assert_eq!(counts(&requests)[1..], [0, 0], "{kind:?}");
        let seen = observe(&mut rx);
        assert!(seen.fallbacks.is_empty(), "{kind:?}");
    }
}

// Given: the stand-in client for a client that could not be built, and one for a backend that is
//        not set up
// When: the capacity wrapper and the placed client of a launch are asked why they cannot serve
// Then: both answer with what the client answers: the reason for the first, nothing for the
//       second (the user setting it up is `setup_readiness`)
#[tokio::test]
async fn wrappers_delegate_the_reason_a_client_cannot_serve() {
    struct Nothing;
    for (client, expected) in [
        (
            Arc::new(routing::UnavailableClient::new(
                BUILD_FAILED.to_owned(),
                vec![],
                CAPABILITIES,
            )),
            Some(BUILD_FAILED),
        ),
        (
            Arc::new(routing::UnavailableClient::not_set_up(
                "sign in".to_owned(),
                vec![],
                CAPABILITIES,
            )),
            None,
        ),
    ] {
        let wrapped = crate::compose::provider_capacity::CapacityClient::new(
            client.clone(),
            "profile-0",
            ProviderCapacity::from_config(&config::Config::default()),
        );
        assert_eq!(wrapped.unavailable_reason().as_deref(), expected);
        let placed = crate::compose::resident_launch::PlacedClient::new(
            client,
            providers::PreparedLaunch {
                guard: providers::LaunchPart::new(Nothing),
                place: providers::LaunchPart::new(Nothing),
            },
        );
        assert_eq!(placed.unavailable_reason().as_deref(), expected);
    }
}

// Given: a role chain whose head is not set up, with a member that can serve behind it; a chain
//        in which no member can serve; and the head standing in for a client that could not be
//        built
// When: a new run is admitted
// Then: the first is admitted (its send passes the head by) with nothing sent or shown; the
//       second is refused with the typed refusal naming the head, judged without any catalog
//       verification and without recording a backend choice for the members it only looked at;
//       the third is admitted as it always was
#[tokio::test]
async fn admission_refuses_a_role_chain_only_when_no_member_can_serve() {
    let (mut model, requests) = chain(&[Kind::NotSetUp, Kind::NotSetUp, Kind::Healthy]);
    let mut rx = watch(&mut model);
    model.pin_new_run_backends("served");
    model
        .admit(&invocation("served"), Role::Worker)
        .await
        .unwrap();
    assert!(counts(&requests)[2..].iter().all(|sent| *sent == 0));
    let seen = observe(&mut rx);
    assert!(seen.fallbacks.is_empty() && seen.diagnostics.is_empty());

    let (mut model, _) = chain(&[Kind::NotSetUp, Kind::NotSetUp, Kind::BuildFailed]);
    let mut rx = watch(&mut model);
    model.verification = tokio::sync::OnceCell::new();
    let error = model
        .admit(&invocation("none"), Role::Worker)
        .await
        .unwrap_err();
    assert_eq!(refused(&error), "profile-0");
    assert!(model.verification.get().is_none(), "nothing was verified");
    let backends: Vec<_> = model
        .route_pins("none")
        .into_iter()
        .filter(crate::compose::backend::is_backend_metadata)
        .map(|record| record.profile)
        .collect();
    assert_eq!(backends, ["profile-0"]);
    let severities: Vec<_> = observe(&mut rx)
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.severity)
        .collect();
    assert_eq!(severities, [DiagnosticSeverity::Error]);

    let (model, _) = chain(&[Kind::BuildFailed, Kind::Healthy]);
    model.pin_new_run_backends("built");
    model
        .admit(&invocation("built"), Role::Worker)
        .await
        .unwrap();
}

// Given: a head that is not set up, with a member that can serve behind it
// When: a named head, a final review and an escalation review are admitted
// Then: each is refused with the typed refusal: only a role-chain run passes a member by
#[tokio::test]
async fn admission_keeps_refusing_what_is_not_a_role_chain_run() {
    let (model, requests) = chain(&[Kind::NotSetUp, Kind::Healthy, Kind::Healthy]);
    let escalation = AgentInvocationContext {
        purpose: event_bus::RequestPurpose::EscalationReview,
        ..invocation("escalation")
    };
    let named = AgentInvocationContext {
        model_preference: preference("profile-0"),
        ..invocation("named")
    };
    for (context, role) in [
        (named, Role::Worker),
        (review("review"), Role::Reviewer),
        (escalation, Role::Worker),
    ] {
        model.pin_new_run_backends(&context.run_id);
        let error = model.admit(&context, role).await.unwrap_err();
        assert_eq!(refused(&error), "profile-0", "{}", context.run_id);
    }
    assert_eq!(counts(&requests)[1..], [0, 0]);
}

// Given: a head that is not set up whose quota rule stops it
// When: a run asks for a completion with no selection of its own
// Then: the stand-in is never taken as a member to wait on or reserve: see the tests of the first
//       selection in `setup_required`; here the first request after it is answered by the member
//       the first selection chose
#[tokio::test]
async fn a_run_placed_by_its_first_selection_is_answered_by_its_member() {
    let capacity = stop_rule("profile-0");
    let (mut model, requests) = build(
        &[Kind::NotSetUp, Kind::Healthy, Kind::Healthy],
        vec![None; 3],
        None,
        Some(&capacity),
    );
    let mut rx = watch(&mut model);
    model.pin_new_run_backends("run");
    model.admit(&invocation("run"), Role::Worker).await.unwrap();
    let selection = model
        .initial_provider_selection(&invocation("run"), Role::Worker, false)
        .await
        .unwrap();
    assert!(selection.is_some());

    assert_eq!(answer(&model, "run").await, (Ok(response()), 0));

    assert_eq!(counts(&requests)[1..], [1, 0]);
    assert_passed_by(&observe(&mut rx), 0, 1, &not_set_up(0));
}
