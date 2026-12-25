//! #1855: a run that holds an unfinished Claude Agent SDK summary boundary is admitted, proved a
//! destination and sent its first request (B) without any of those steps moving the run's pins or
//! backend records, and B goes only to the request the boundary was prepared for.

use super::fallback::fixture;
use super::quota_stop::{review, reviewer_model, rule};
use super::*;
use crate::{ProviderCapacity, SdkFirstRequest};

pub(super) fn verified(model: &mut RoutedModel) {
    model.verification = tokio::sync::OnceCell::new_with(Some(
        model
            .providers
            .iter()
            .map(|(name, provider)| (name.clone(), Ok(provider.profile.models.clone())))
            .collect(),
    ));
}

pub(super) fn on_sdk(model: &mut RoutedModel, profile: &str) {
    let profile = &mut model.providers.get_mut(profile).unwrap().profile;
    profile.new_run_backend = Some(config::SubscriptionBackend::AgentSdk);
    profile.backend_explicit = true;
}

pub(super) fn invocation(run: &str) -> AgentInvocationContext {
    AgentInvocationContext {
        run_id: run.to_owned(),
        purpose: event_bus::RequestPurpose::Agent,
        ..Default::default()
    }
}

pub(super) fn work() -> Vec<Message> {
    vec![Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "work".to_owned(),
        }],
    }]
}

pub(super) fn route(index: usize) -> routing::ResolvedRoute {
    routing::ResolvedRoute {
        profile: format!("profile-{index}"),
        model_id: format!("model-{index}"),
        attributes: config::ModelAttributes::default(),
    }
}

pub(super) fn cool_down(model: &RoutedModel, run: &str, index: usize) {
    model.record_cooldown(
        &route(index),
        routing::FailureKind::Quota,
        Some(std::time::Duration::from_secs(3600)),
        run,
        None,
    );
}

/// What a run's records say of where it stands: its pins and the backend it was recorded on.
pub(super) fn records(model: &RoutedModel, run: &str) -> String {
    format!("{:?}", model.route_pins(run))
}

// Given: a run pinned to member A of a two-member chain, the record of a boundary that stopped
//        its SDK session, and A first usable, then in cooldown
// When: the run is admitted as the holder of that boundary, and then as an ordinary run
// Then: while A is usable it is admitted and the pin stays; with A unusable it is refused with
//       the admission reason and nothing was moved (the pins are as they were), where an ordinary
//       admission moves the run to B
#[tokio::test]
async fn a_stopped_run_is_admitted_without_moving_its_pins() {
    let (mut model, _) = super::fallback::fixture_with_efforts(vec![None, None], &[None, None]);
    verified(&mut model);
    model
        .admit(&invocation("run-1"), Role::Worker)
        .await
        .unwrap();
    let pinned = records(&model, "run-1");
    assert!(pinned.contains("profile-0"), "{pinned}");

    model
        .admit_stopped(&invocation("run-1"), Role::Worker, Some("ckpt-1"))
        .await
        .expect("the pinned member is usable");
    assert_eq!(records(&model, "run-1"), pinned);

    cool_down(&model, "run-1", 0);
    let refused = model
        .admit_stopped(&invocation("run-1"), Role::Worker, Some("ckpt-1"))
        .await
        .expect_err("the pinned member is not usable");
    let text = refused.to_string();
    assert!(
        text.contains("cannot be admitted")
            && text.contains("ckpt-1")
            && text.contains("nothing was moved or sent"),
        "{text}"
    );
    assert_eq!(records(&model, "run-1"), pinned, "nothing was moved");

    let unreadable = model
        .admit_stopped(&invocation("run-1"), Role::Worker, None)
        .await
        .expect_err("still unusable");
    assert!(unreadable.to_string().contains("could not be read"));
    assert_eq!(records(&model, "run-1"), pinned);

    model
        .admit(&invocation("run-1"), Role::Worker)
        .await
        .expect("an ordinary admission moves on");
    let moved = records(&model, "run-1");
    assert!(moved.contains("profile-1"), "{moved}");
}

async fn complete_once(model: &RoutedModel, run: &str) {
    model.admit(&invocation(run), Role::Worker).await.unwrap();
    model
        .complete(&invocation(run), Role::Worker, &work(), &[])
        .await
        .unwrap();
}

// Given: a final-review run pinned to the member that cannot use tools (its saved pin), with a
//        member that can, and a stopped boundary
// When: it is admitted as the holder of that boundary
// Then: the review keeps the tool capability check that every review admission has: the member
//       it is pinned to is not a candidate, so it is refused, and nothing is pinned elsewhere
#[tokio::test]
async fn a_stopped_review_run_keeps_the_tool_capability_check_of_review_admission() {
    let capacity = ProviderCapacity::from_config(&rule("profile-0"));
    let model = reviewer_model(&capacity);
    model.admit(&review("run-r"), Role::Reviewer).await.unwrap();
    let [pin] = model.route_pins("run-r").try_into().expect("one pin");
    assert_eq!(pin.position, 0);
    model
        .admit_stopped(&review("run-r"), Role::Reviewer, Some("ckpt-1"))
        .await
        .expect("the member that can use tools is where the run stands");

    model.affinity.lock().unwrap().pin(
        "run-r",
        &pin.chain,
        routing::RoutePin {
            position: 1,
            profile: "profile-1".into(),
            model: "model-1".into(),
            attributes: Default::default(),
        },
    );
    let pinned = records(&model, "run-r");
    assert!(pinned.contains("profile-1"), "{pinned}");
    let refused = model
        .admit_stopped(&review("run-r"), Role::Reviewer, Some("ckpt-1"))
        .await
        .expect_err("a member that cannot use tools is not a candidate of a review");
    assert!(
        refused.to_string().contains("cannot be admitted"),
        "{refused}"
    );
    assert_eq!(
        records(&model, "run-r"),
        pinned,
        "nothing was pinned elsewhere"
    );
}

// Given: members of a chain that are not served by the SDK summary host (stub clients)
// When: the request that follows a stopped boundary is proved
// Then: no destination is proved, and the run's pins and backend records are untouched
#[tokio::test]
async fn a_member_that_is_not_the_sdk_host_proves_no_destination() {
    let (mut model, _) = fixture(vec![None, None]);
    verified(&mut model);
    on_sdk(&mut model, "profile-0");
    complete_once(&model, "run-1").await;
    let before = records(&model, "run-1");
    let proved = model
        .sdk_recovery_request(
            &invocation("run-1"),
            Role::Worker,
            &work(),
            &[],
            &crate::ResponsesReplayState::default(),
        )
        .await;
    assert_eq!(proved, Ok(None));
    assert_eq!(records(&model, "run-1"), before);
}

// Given: a run on the SDK backend whose first request after a stopped boundary was prepared as
//        `first`
// When: it is sent with `first` unchanged, with each part changed, with its pinned member
//       unusable, and without `first`
// Then: the unchanged one is sent once; every other is refused with the recovery reason before
//       anything is sent, and the run's pins and the members' request counts are untouched; the
//       request without `first` is an ordinary request (it moves to the next member as any other)
#[tokio::test]
async fn a_recovered_first_request_is_sent_only_as_it_was_prepared() {
    let (mut model, requests) =
        super::fallback::fixture_with_efforts(vec![None, None], &[None, None]);
    on_sdk(&mut model, "profile-0");
    on_sdk(&mut model, "profile-1");
    verified(&mut model);
    complete_once(&model, "run-0").await;
    let sent = requests[0].lock().unwrap()[0].clone();
    let first = SdkFirstRequest::of(&route(0), config::EditToolConfig::Edit, &sent);
    let prepared_edit = model.route_edit_tool("profile-0", "model-0").unwrap();
    let first = SdkFirstRequest {
        edit_tool: prepared_edit,
        ..first
    };
    let bus = EventBus::new(16);
    let send = |run: &str, first: Option<SdkFirstRequest>| {
        let invocation = invocation(run);
        let model = &model;
        let bus = &bus;
        async move {
            model
                .complete_streaming_with_replay_reserved(
                    &invocation,
                    Role::Worker,
                    &work(),
                    &[],
                    bus,
                    &crate::ResponsesReplayState::default(),
                    None,
                    first.as_ref(),
                    &crate::MainCall::default(),
                )
                .await
        }
    };
    let counts = || -> Vec<usize> {
        requests
            .iter()
            .map(|seen| seen.lock().unwrap().len())
            .collect()
    };

    complete_once(&model, "run-1").await;
    let before_unchanged = counts();
    send("run-1", Some(first.clone()))
        .await
        .expect("the request as it was prepared is sent");
    assert_eq!(counts()[0], before_unchanged[0] + 1, "sent once");
    let (before_pins, before_counts) = (records(&model, "run-1"), counts());
    let changes: Vec<(&str, SdkFirstRequest)> = vec![
        (
            "output limit",
            SdkFirstRequest {
                max_tokens: Some(7),
                ..first.clone()
            },
        ),
        (
            "reasoning effort",
            SdkFirstRequest {
                reasoning_effort: Some("high".into()),
                ..first.clone()
            },
        ),
        (
            "tools",
            SdkFirstRequest {
                tools: vec!["extra".into()],
                ..first.clone()
            },
        ),
        (
            "route",
            SdkFirstRequest {
                route: route(1),
                ..first.clone()
            },
        ),
    ];
    for (what, changed) in changes {
        let refused = send("run-1", Some(changed)).await.unwrap_err().to_string();
        assert!(
            refused.contains("goes only to the request it was prepared for")
                && refused.contains("nothing was sent"),
            "{what}: {refused}"
        );
        assert_eq!(counts(), before_counts, "{what}: nothing was sent");
        assert_eq!(records(&model, "run-1"), before_pins, "{what}");
    }

    cool_down(&model, "run-1", 0);
    let unavailable = send("run-1", Some(first.clone())).await.unwrap_err();
    assert!(
        unavailable
            .to_string()
            .contains("goes only to the request it was prepared for"),
        "{unavailable}"
    );
    assert_eq!(counts(), before_counts, "the pinned member is not left");
    assert_eq!(records(&model, "run-1"), before_pins);
    let ordinary = send("run-1", None).await;
    assert!(
        matches!(ordinary, Err(RuntimeError::ModelSwitch { .. })),
        "an ordinary request moves on as it always does: {ordinary:?}"
    );
}

// Given: a first request of a recovered boundary, and a member that is not served by the SDK
// When: it is sent
// Then: it is refused before the member's client is reached
#[tokio::test]
async fn a_recovered_first_request_never_reaches_another_backend() {
    let (model, requests) = fixture(vec![None, None]);
    let first = SdkFirstRequest {
        route: route(0),
        max_tokens: None,
        reasoning_effort: None,
        edit_tool: config::EditToolConfig::Edit,
        tools: Vec::new(),
    };
    let refused = model
        .complete_streaming_with_replay_reserved(
            &invocation("run-1"),
            Role::Worker,
            &work(),
            &[],
            &EventBus::new(16),
            &crate::ResponsesReplayState::default(),
            None,
            Some(&first),
            &crate::MainCall::default(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("not served by the Claude Agent SDK"),
        "{refused}"
    );
    assert!(requests.iter().all(|seen| seen.lock().unwrap().is_empty()));
    assert_eq!(records(&model, "run-1"), "[]");
}

/// A stub client that is also an SDK staging host whose finding is the trait's own (`None`): what
/// the host says of a record that resumes as it stands.
struct Hosted(super::StubClient);

#[async_trait::async_trait]
impl providers::ProviderClient for Hosted {
    fn capabilities(&self) -> providers::ProviderCapabilities {
        self.0.capabilities()
    }

    async fn supports_tool_choice_none(&self, request: &ChatRequest) -> bool {
        self.0.supports_tool_choice_none(request).await
    }

    async fn send(
        &self,
        auth: &providers::ProviderAuth,
        request: &ChatRequest,
    ) -> Result<providers::ChatResponse, providers::ProviderError> {
        self.0.send(auth, request).await
    }

    async fn stream(
        &self,
        auth: &providers::ProviderAuth,
        request: &ChatRequest,
    ) -> Result<providers::DeltaStream, providers::ProviderError> {
        self.0.stream(auth, request).await
    }

    fn summary_boundary_host(&self) -> Option<&dyn providers::SummaryBoundaryHost> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl providers::SummaryBoundaryHost for Hosted {
    async fn stage_summary_boundary(
        &self,
        _: &ChatRequest,
        _: &[Message],
        _: &providers::sdk_boundary::SdkBoundary,
    ) -> Result<providers::provider::claude_agent_sdk::StagedCandidate, providers::ProviderError>
    {
        unreachable!("a finding is asked for, nothing is staged")
    }

    async fn stage_summary_boundary_over_open_batch(
        &self,
        _: &ChatRequest,
        _: &[Message],
        _: &providers::sdk_boundary::SdkBoundary,
    ) -> Result<providers::provider::claude_agent_sdk::StagedCandidate, providers::ProviderError>
    {
        unreachable!("a finding is asked for, nothing is staged")
    }

    async fn member_summary_grounded(
        &self,
        _: &ChatRequest,
        _: &[Message],
        _: &providers::sdk_boundary::SdkBoundary,
    ) -> Result<bool, providers::ProviderError> {
        Ok(false)
    }
}

/// The question the restart's summary step asks before it decides anything: the finding for an
/// unactivated restore of `run`, with the route resolved on a copy of the run's affinity.
async fn probe(
    model: &RoutedModel,
    run: &str,
) -> Result<Option<providers::sdk_boundary::Finding>, crate::SdkBoundaryRefusal> {
    use providers::sdk_boundary::{BoundaryFact, RestartFact, SdkBoundary};
    let boundary = SdkBoundary::new(
        "probe",
        run,
        vec![BoundaryFact::Unactivated {
            restart: RestartFact::default(),
            evidence: None,
        }],
    )
    .unwrap();
    let before = work();
    model
        .restart_summary_finding(crate::SdkBoundaryRequest {
            invocation: &invocation(run),
            role: Role::Worker,
            boundary: &boundary,
            before: &before,
            after: &before,
            tools: &[],
            open_batch: false,
            recovery: true,
        })
        .await
}

fn affinity(model: &RoutedModel) -> routing::SessionAffinity {
    model.affinity.lock().unwrap().clone()
}

// Given: three runs pinned to member A of a two-member chain, and A then in cooldown
// When: one is asked the restart's read-only question (`recovery`), then it and a twin that was
//       never asked are admitted as ordinary runs, and a third is asked for its summary
//       destination
// Then: the question fails (the pinned member cannot be used) and moves nothing: the affinity
//       is as it was, and the admitted run lands where its twin does, on B; the destination
//       look, which is not read-only, moves its run's pin
#[tokio::test]
async fn the_restart_question_does_not_move_a_run_off_a_member_that_cannot_be_used() {
    let (mut model, _) = super::fallback::fixture_with_efforts(vec![None, None], &[None, None]);
    verified(&mut model);
    for run in ["run-asked", "run-twin", "run-looked"] {
        model.admit(&invocation(run), Role::Worker).await.unwrap();
    }
    let pinned = records(&model, "run-asked");
    assert!(pinned.contains("profile-0"), "{pinned}");
    for run in ["run-asked", "run-twin", "run-looked"] {
        cool_down(&model, run, 0);
    }
    let before = affinity(&model);

    let error = probe(&model, "run-asked")
        .await
        .expect_err("the pinned member is not usable");
    assert!(error.0.contains("is not available now"), "{}", error.0);
    assert_eq!(affinity(&model), before, "nothing was pinned or recorded");

    for run in ["run-asked", "run-twin"] {
        model.admit(&invocation(run), Role::Worker).await.unwrap();
    }
    let moved = records(&model, "run-asked");
    assert!(moved.contains("profile-1"), "{moved}");
    assert_eq!(moved, records(&model, "run-twin"), "as a run never asked");

    model
        .sdk_summary_destination(&invocation("run-looked"), Role::Worker, &[])
        .await
        .unwrap();
    assert_ne!(
        records(&model, "run-looked"),
        pinned,
        "the destination look is the one that moves the pin"
    );
}

// Given: a run on a profile that is not served by the SDK, and a profile that is, whose host
//        finds nothing (the record resumes as it stands), the run admitted and a run never
//        admitted
// When: the restart's read-only question is asked for each
// Then: it answers `None` and the affinity (pins, backends, first responses) is exactly as it was
#[tokio::test]
async fn the_restart_question_finds_nothing_and_records_nothing_for_a_record_that_resumes() {
    let (mut model, _) = super::fallback::fixture_with_efforts(vec![None, None], &[None, None]);
    verified(&mut model);
    model
        .admit(&invocation("run-1"), Role::Worker)
        .await
        .unwrap();
    let before = affinity(&model);
    assert_eq!(probe(&model, "run-1").await, Ok(None), "not the SDK");
    assert_eq!(affinity(&model), before);

    on_sdk(&mut model, "profile-0");
    let stub = super::StubClient {
        result: Ok(super::response()),
        requests: Arc::default(),
    };
    model.providers.get_mut("profile-0").unwrap().client = Arc::new(Hosted(stub));
    model
        .admit(&invocation("run-2"), Role::Worker)
        .await
        .unwrap();
    let before = affinity(&model);
    for run in ["run-2", "run-never-admitted"] {
        assert_eq!(probe(&model, run).await, Ok(None), "{run}");
        assert_eq!(affinity(&model), before, "{run}");
    }
}
