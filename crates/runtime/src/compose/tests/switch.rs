use std::collections::VecDeque;

use super::fallback::{EffortRefusing, fixture_with};
use super::*;
use providers::{CompactionResult, Compactor};

/// Answers with the queued results first, then succeeds; optionally replays compaction.
pub(super) struct QueueClient {
    replies: Mutex<VecDeque<Result<ChatResponse, ProviderError>>>,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
    replays: bool,
}

impl QueueClient {
    pub(super) fn install(
        model: &mut RoutedModel,
        profile: &str,
        replies: Vec<Result<ChatResponse, ProviderError>>,
        replays: bool,
    ) -> Arc<Mutex<Vec<ChatRequest>>> {
        let requests = Arc::new(Mutex::new(Vec::new()));
        model.providers.get_mut(profile).unwrap().client = Arc::new(Self {
            replies: Mutex::new(replies.into()),
            requests: requests.clone(),
            replays,
        });
        requests
    }
}

#[async_trait]
impl Compactor for QueueClient {
    async fn compact(&self, _request: &ChatRequest) -> Result<CompactionResult, ProviderError> {
        Ok(CompactionResult {
            origin: None,
            usage_reported: true,
            encrypted_content: "opaque".into(),
            usage: Usage::default(),
        })
    }
}

#[async_trait]
impl ProviderClient for QueueClient {
    fn compactor(&self) -> Option<&dyn Compactor> {
        self.replays.then_some(self as &dyn Compactor)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: false,
            tool_use: true,
            reasoning: false,
        }
    }

    async fn send(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(response()))
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        Err(ProviderError::Request("stream unsupported".to_string()))
    }
}

fn text(role: MessageRole, text: impl Into<String>) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn history_with_checkpoint_blob() -> Vec<Message> {
    vec![
        text(MessageRole::User, "goal"),
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Compaction {
                origin: None,
                encrypted_content: "opaque".into(),
            }],
        },
        text(MessageRole::User, "continue"),
    ]
}

fn carries_blob(request: &ChatRequest) -> bool {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Compaction { .. }))
}

fn pin(position: usize) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: "worker".into(),
        position,
        profile: format!("profile-{position}"),
        model: format!("model-{position}"),
        attributes: Default::default(),
    }
}

async fn send(
    model: &RoutedModel,
    purpose: event_bus::RequestPurpose,
    messages: &[Message],
) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(
            &AgentInvocationContext {
                attempts: None,
                run_id: "run".into(),
                purpose,
                ..Default::default()
            },
            Role::Worker,
            messages,
            &[],
        )
        .await
}

#[tokio::test]
async fn checkpoint_blob_is_never_sent_to_a_member_that_cannot_replay_it() {
    // Given: the replaying head fails, and the next member has no official compaction.
    let (mut model, _) = fixture_with(vec![None, None], &[], &[]);
    let head = QueueClient::install(
        &mut model,
        "profile-0",
        vec![Ok(response()), Err(ProviderError::Timeout)],
        true,
    );
    let next = QueueClient::install(&mut model, "profile-1", vec![], false);
    send(&model, event_bus::RequestPurpose::Agent, &[])
        .await
        .unwrap();
    // When: the history carries the head's checkpoint blob.
    let result = send(
        &model,
        event_bus::RequestPurpose::Agent,
        &history_with_checkpoint_blob(),
    )
    .await;
    // Then: the loop is asked to re-summarize first, and the pin already moved.
    assert_eq!(
        result,
        Err(RuntimeError::ModelSwitch {
            member: Some(Box::new(routing::member_key(
                "profile-1",
                "model-1",
                Default::default()
            ))),
            selected: "profile-1/model-1".into(),
            resummarize: true,
            last_failure: Some("profile=profile-0 model=model-0: timeout".into()),
        })
    );
    assert!(carries_blob(&head.lock().unwrap()[1]));
    assert!(next.lock().unwrap().is_empty());
    assert_eq!(model.route_pins("run"), [pin(1)]);
}

#[tokio::test]
async fn a_pinned_member_that_cannot_carry_its_effort_moves_through_the_switch() {
    // Given: a run pinned to a head whose backend cannot carry the effort of its chain entry.
    let (mut model, requests) = fixture_with(vec![None, None], &[Some("high"), Some("low")], &[]);
    let refused = EffortRefusing::install(&mut model, "profile-0", Some("high"), Ok(response()));
    model.restore_route_pins("run", &[pin(0)]);
    // When
    let switch = send(&model, event_bus::RequestPurpose::Agent, &[]).await;
    // Then: the loop is told to switch, and nothing was sent to either member.
    assert_eq!(
        switch,
        Err(RuntimeError::ModelSwitch {
            member: Some(Box::new(routing::member_key(
                "profile-1",
                "model-1",
                Default::default()
            ))),
            selected: "profile-1/model-1".into(),
            resummarize: false,
            last_failure: Some("profile=profile-0 model=model-0: provider unavailable".into()),
        })
    );
    assert!(refused.lock().unwrap().is_empty());
    assert!(requests[1].lock().unwrap().is_empty());
    assert_eq!(model.route_pins("run"), [pin(1)]);
}

#[tokio::test]
async fn replaying_member_receives_the_checkpoint_blob() {
    // Given: the head replays official compaction.
    let (mut model, _) = fixture_with(vec![None], &[], &[]);
    let head = QueueClient::install(&mut model, "profile-0", vec![], true);
    send(&model, event_bus::RequestPurpose::Agent, &[])
        .await
        .unwrap();
    // When
    let result = send(
        &model,
        event_bus::RequestPurpose::Agent,
        &history_with_checkpoint_blob(),
    )
    .await;
    // Then: the blob is forwarded untouched.
    assert_eq!(result, Ok(response()));
    assert!(carries_blob(&head.lock().unwrap()[1]));
}

#[tokio::test]
async fn a_switch_returns_to_the_loop_before_the_new_member_is_sent_to() {
    // Given: a run pinned to a head that times out.
    let (model, requests) = fixture_with(vec![Some(ProviderError::Timeout), None], &[], &[]);
    model.restore_route_pins("run", &[pin(0)]);
    let history = [text(MessageRole::User, "history")];
    // When
    let switch = send(&model, event_bus::RequestPurpose::Agent, &history).await;
    // Then: the loop may compact for the new member's window before anything reaches it.
    assert_eq!(
        switch,
        Err(RuntimeError::ModelSwitch {
            member: Some(Box::new(routing::member_key(
                "profile-1",
                "model-1",
                Default::default()
            ))),
            selected: "profile-1/model-1".into(),
            resummarize: false,
            last_failure: Some("profile=profile-0 model=model-0: timeout".into()),
        })
    );
    assert!(requests[1].lock().unwrap().is_empty());
    // When: the loop sends again on the new pin.
    let resent = send(&model, event_bus::RequestPurpose::Agent, &history).await;
    // Then: the pinned member is no longer a switch, so the request goes out.
    assert_eq!(resent, Ok(response()));
    assert_eq!(requests[1].lock().unwrap().len(), 1);
}

#[tokio::test]
async fn summary_skips_members_too_small_for_the_input_and_keeps_the_pin() {
    // Given: the run is pinned to a member whose window cannot hold the summary input.
    let (mut model, requests) = fixture_with(vec![None, None], &[], &[]);
    model.configured_windows = BTreeMap::from([("profile-0/model-0".into(), 1_000)]);
    model.restore_route_pins("run", &[pin(0)]);
    let history = [text(MessageRole::User, "history ".repeat(2_000))];
    // When: the loop summarizes.
    let result = send(&model, event_bus::RequestPurpose::Compaction, &history).await;
    // Then: the summary uses the next member that fits, and the run stays pinned.
    assert_eq!(result, Ok(response()));
    assert!(requests[0].lock().unwrap().is_empty());
    assert_eq!(requests[1].lock().unwrap().len(), 1);
    assert_eq!(model.route_pins("run"), [pin(0)]);
}

#[tokio::test]
async fn compactor_chain_overrides_the_role_chain_for_summaries() {
    // Given: a worker chain of route-0 → route-1 and a compactor chain of route-1 only.
    let (mut model, requests) = fixture_with(vec![None, None], &[None, None], &[]);
    model.agents.roles.compactor.models = vec![config::ChainEntryConfig {
        when_unavailable: Default::default(),
        preset: None,
        route: "route-1".into(),
        reasoning_effort: None,
    }];
    let history = [text(MessageRole::User, "work")];
    // When
    let summary = send(&model, event_bus::RequestPurpose::Compaction, &history).await;
    let reply = send(&model, event_bus::RequestPurpose::Agent, &history).await;
    // Then: only the summary used the compactor chain.
    assert_eq!((summary, reply), (Ok(response()), Ok(response())));
    assert_eq!(requests[0].lock().unwrap().len(), 1);
    assert_eq!(requests[1].lock().unwrap().len(), 1);
}

async fn send_stage(
    model: &RoutedModel,
    summary_stage: crate::SummaryStage,
    messages: &[Message],
) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(
            &AgentInvocationContext {
                run_id: "run".into(),
                purpose: event_bus::RequestPurpose::Compaction,
                summary_stage,
                ..Default::default()
            },
            Role::Worker,
            messages,
            &[],
        )
        .await
}

fn stages_of(model: &RoutedModel) -> Vec<crate::SummaryStage> {
    model.summary_stages(
        &AgentInvocationContext {
            run_id: "run".into(),
            purpose: event_bus::RequestPurpose::Compaction,
            ..Default::default()
        },
        Role::Worker,
    )
}

fn compactor_routes(model: &mut RoutedModel, routes: &[&str]) {
    model.agents.roles.compactor.models = routes
        .iter()
        .map(|route| config::ChainEntryConfig {
            when_unavailable: Default::default(),
            preset: None,
            route: (*route).into(),
            reasoning_effort: None,
        })
        .collect();
}

#[tokio::test]
async fn a_summary_candidate_sends_only_its_member_without_falling_back() {
    // Given: a three-member chain whose middle member fails.
    let (mut model, requests) = fixture_with(
        vec![None, Some(ProviderError::Timeout), None],
        &[None, None, None],
        &[],
    );
    compactor_routes(&mut model, &["route-2"]);
    model.restore_route_pins("run", &[pin(1)]);
    // When: that member is the candidate.
    let result = send_stage(
        &model,
        crate::SummaryStage::Role(1),
        &[text(MessageRole::User, "work")],
    )
    .await;
    // Then: only it was asked, and the run's pin did not move.
    assert!(result.is_err());
    assert_eq!(requests[1].lock().unwrap().len(), 1);
    assert!(requests[0].lock().unwrap().is_empty());
    assert!(requests[2].lock().unwrap().is_empty());
    assert_eq!(model.route_pins("run"), [pin(1)]);
}

#[tokio::test]
async fn a_compactor_candidate_sends_the_member_at_its_position_regardless_of_the_pin() {
    // Given: a run pinned to member 0 and a compactor chain of route-2, route-1.
    let (mut model, requests) = fixture_with(vec![None, None, None], &[None, None, None], &[]);
    compactor_routes(&mut model, &["route-2", "route-1"]);
    model.restore_route_pins("run", &[pin(0)]);
    // When: the second compactor member is the candidate.
    let result = send_stage(
        &model,
        crate::SummaryStage::Compactor(1),
        &[text(MessageRole::User, "work")],
    )
    .await;
    // Then: only it was asked.
    assert_eq!(result, Ok(response()));
    assert!(requests[0].lock().unwrap().is_empty());
    assert_eq!(requests[1].lock().unwrap().len(), 1);
    assert!(requests[2].lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_summary_candidate_that_cannot_hold_the_input_is_refused_without_a_request() {
    // Given: the first member's window is too small for the input.
    let (mut model, requests) = fixture_with(vec![None, None], &[None, None], &[]);
    model.configured_windows = BTreeMap::from([("profile-0/model-0".into(), 1_000)]);
    let history = [text(MessageRole::User, "history ".repeat(2_000))];
    // When: it is the candidate.
    let result = send_stage(&model, crate::SummaryStage::Role(0), &history).await;
    // Then: no other member stands in for it, and nothing was sent.
    assert!(result.is_err());
    assert!(requests[0].lock().unwrap().is_empty());
    assert!(requests[1].lock().unwrap().is_empty());
}

#[tokio::test]
async fn candidates_follow_the_chains_own_order_from_the_pin() {
    use crate::SummaryStage::{Compactor, Role as Member};
    // Given: a chain of three separate pools, a compactor chain of one, and a run pinned to the
    // last member.
    let (mut model, _) = fixture_with(vec![None, None, None], &[None, None, None], &[]);
    compactor_routes(&mut model, &["route-1"]);
    model.restore_route_pins("run", &[pin(2)]);
    // When / Then: the run's own model, the compactor, then the chain as the router walks it from
    // the pin (back to the head, not from where the pinned member was cut out).
    assert_eq!(
        stages_of(&model),
        [Member(2), Compactor(0), Member(0), Member(1)]
    );
    // And from the middle: onward first, then round to the head.
    model.restore_route_pins("run", &[pin(1)]);
    assert_eq!(
        stages_of(&model),
        [Member(1), Compactor(0), Member(2), Member(0)]
    );
}

/// Asks the candidates of a summary in order, as the summary loop does, until one answers.
async fn first_answer(model: &RoutedModel) -> Option<crate::SummaryStage> {
    for stage in stages_of(model) {
        if send_stage(model, stage, &[text(MessageRole::User, "work")])
            .await
            .is_ok()
        {
            return Some(stage);
        }
    }
    None
}

fn rate_limited(seconds: u64) -> ProviderError {
    ProviderError::RateLimited {
        retry_after: Some(std::time::Duration::from_secs(seconds)),
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_candidate_is_sent_once_and_the_compactor_is_next() {
    for failure in [ProviderError::Timeout, rate_limited(5)] {
        // Given: the pinned member A fails once and would succeed if it were sent again; the
        // compactor's member C succeeds.
        let (mut model, _) = fixture_with(vec![None, None, None], &[None, None, None], &[]);
        let a = QueueClient::install(&mut model, "profile-0", vec![Err(failure)], false);
        let b = QueueClient::install(&mut model, "profile-1", vec![], false);
        let c = QueueClient::install(&mut model, "profile-2", vec![], false);
        compactor_routes(&mut model, &["route-2"]);
        model.restore_route_pins("run", &[pin(0)]);
        let started = tokio::time::Instant::now();
        // When: the summary asks its candidates in order.
        let answered = first_answer(&model).await;
        // Then: A was sent once, C answered next, and no one waited for A's Retry-After.
        assert_eq!(answered, Some(crate::SummaryStage::Compactor(0)));
        assert_eq!(a.lock().unwrap().len(), 1);
        assert!(b.lock().unwrap().is_empty());
        assert_eq!(c.lock().unwrap().len(), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(model.route_pins("run"), [pin(0)]);
    }
}

// Given: a pinned member A that fails, and a compactor chain of B then C, where a quota rule stops B
// When: the summary asks its candidates in order
// Then: B is passed over without a request and C answers; once B's stop is released it is sent
//       to again; the role chain's own stopped member is still asked (only the compactor avoids it)
#[tokio::test(start_paused = true)]
async fn a_compactor_candidate_stopped_by_its_quota_rule_is_passed_over() {
    let mut config = config::Config::default();
    config.providers.insert(
        "profile-1".into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: Some(90),
            ..Default::default()
        },
    );
    let capacity = crate::ProviderCapacity::from_config(&config);
    let stop = |stopped: bool| {
        let (version, _) = capacity.applied_stop_profiles();
        let stops = stopped
            .then(|| ("profile-1".to_owned(), "quota 92% ≥ 90%".to_owned()))
            .into_iter()
            .collect();
        assert!(capacity.replace_quota_stops(version, stops));
    };
    let (mut model, _) = fixture_with(vec![None, None, None], &[None, None, None], &[]);
    let a = QueueClient::install(
        &mut model,
        "profile-0",
        vec![Err(ProviderError::Timeout)],
        false,
    );
    let b = QueueClient::install(&mut model, "profile-1", vec![], false);
    let c = QueueClient::install(&mut model, "profile-2", vec![], false);
    compactor_routes(&mut model, &["route-1", "route-2"]);
    let model = model.with_capacity(capacity.clone());
    model.restore_route_pins("run", &[pin(0)]);
    stop(true);

    let answered = first_answer(&model).await;

    assert_eq!(answered, Some(crate::SummaryStage::Compactor(1)));
    assert_eq!(a.lock().unwrap().len(), 1);
    assert!(
        b.lock().unwrap().is_empty(),
        "nothing was sent to the stopped member"
    );
    assert_eq!(c.lock().unwrap().len(), 1);

    let history = [text(MessageRole::User, "work")];
    assert!(
        send_stage(&model, crate::SummaryStage::Compactor(0), &history)
            .await
            .is_err()
    );
    assert!(
        send_stage(&model, crate::SummaryStage::Role(1), &history)
            .await
            .is_ok(),
        "the role chain's member is not judged by the quota rule"
    );
    assert_eq!(b.lock().unwrap().len(), 1);
    stop(false);
    assert!(
        send_stage(&model, crate::SummaryStage::Compactor(0), &history)
            .await
            .is_ok()
    );
    assert_eq!(b.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_cooldown_recorded_by_a_candidate_keeps_it_from_being_sent_again() {
    // Given: the pinned member A was rate limited by a summary request.
    let (mut model, _) = fixture_with(vec![None, None], &[None, None], &[]);
    let a = QueueClient::install(&mut model, "profile-0", vec![Err(rate_limited(60))], false);
    model.restore_route_pins("run", &[pin(0)]);
    let history = [text(MessageRole::User, "work")];
    assert!(
        send_stage(&model, crate::SummaryStage::Role(0), &history)
            .await
            .is_err()
    );
    // When: it is asked again while it cools down.
    let again = send_stage(&model, crate::SummaryStage::Role(0), &history).await;
    // Then: nothing is sent.
    assert!(again.is_err());
    assert_eq!(a.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_pinned_members_aliases_are_left_out_of_the_rest_but_not_the_compactor() {
    use crate::SummaryStage::{Compactor, Role as Member};
    // Given: a chain whose first and last entries resolve to the same member (they differ only in
    // reasoning effort), a run pinned to the first, and a compactor naming the same member.
    let (mut model, _) = fixture_with(vec![None, None], &[None, None], &[]);
    model.agents.worker.base.models = vec![
        config::ChainEntryConfig {
            when_unavailable: Default::default(),
            preset: None,
            route: "route-0".into(),
            reasoning_effort: None,
        },
        config::ChainEntryConfig {
            when_unavailable: Default::default(),
            preset: None,
            route: "route-1".into(),
            reasoning_effort: None,
        },
        config::ChainEntryConfig {
            when_unavailable: Default::default(),
            preset: None,
            route: "route-0".into(),
            reasoning_effort: Some("high".into()),
        },
    ];
    compactor_routes(&mut model, &["route-0"]);
    model.restore_route_pins("run", &[pin(0)]);
    // When / Then: the alias at position 2 is not tried as a fallback; the compactor's own entry is.
    assert_eq!(stages_of(&model), [Member(0), Compactor(0), Member(1)]);
    assert_eq!(model.route_pins("run"), [pin(0)]);
}

#[tokio::test(start_paused = true)]
async fn availability_is_judged_when_a_candidates_turn_comes() {
    use crate::SummaryStage::Compactor;
    // Given: the compactor's member C was rate limited for 5 s by an earlier summary.
    let (mut model, _) = fixture_with(vec![None, None], &[None, None], &[]);
    let c = QueueClient::install(&mut model, "profile-1", vec![Err(rate_limited(5))], false);
    compactor_routes(&mut model, &["route-1"]);
    model.restore_route_pins("run", &[pin(0)]);
    let history = [text(MessageRole::User, "work")];
    assert!(send_stage(&model, Compactor(0), &history).await.is_err());
    // When: the candidates are chosen while C cools down
    // Then: C is still one of them, but it is not sent while it cools down ...
    assert!(stages_of(&model).contains(&Compactor(0)));
    assert!(send_stage(&model, Compactor(0), &history).await.is_err());
    assert_eq!(c.lock().unwrap().len(), 1);
    // ... and is sent once its cooldown has passed, as it would have been had the earlier
    // candidates taken that long.
    tokio::time::advance(std::time::Duration::from_secs(6)).await;
    assert_eq!(
        send_stage(&model, Compactor(0), &history).await,
        Ok(response())
    );
    assert_eq!(c.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn without_a_compactor_or_with_a_chosen_model_a_summary_is_not_staged() {
    // Given: a chain and no compactor.
    let (mut model, _) = fixture_with(vec![None, None], &[None, None], &[]);
    // Then: the summary is the one request it always was.
    assert_eq!(stages_of(&model), [crate::SummaryStage::Whole]);
    // And so it is with a compactor when the user chose the model.
    compactor_routes(&mut model, &["route-1"]);
    let chosen = AgentInvocationContext {
        run_id: "run".into(),
        model_preference: Some(crate::ModelPreference {
            profile: "profile-0".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    };
    assert_eq!(
        model.summary_stages(&chosen, Role::Worker),
        [crate::SummaryStage::Whole]
    );
}

#[tokio::test]
async fn fallback_without_official_compaction_resummarizes_the_checkpoint_end_to_end() {
    fallback_resummarizes_checkpoint(false).await;
}

pub(super) async fn fallback_resummarizes_checkpoint(edit_switch: bool) {
    // Given: a replaying head with a 32K window that compacts once, then runs out of quota.
    let mut big = response();
    big.message.content = vec![ContentBlock::Text {
        text: "history ".repeat(16_000),
    }];
    let (mut model, _) = fixture_with(vec![None, None], &[], &[32_000, 1_000_000]);
    let head = QueueClient::install(
        &mut model,
        "profile-0",
        vec![
            Ok(big),
            Err(ProviderError::Http {
                status: 402,
                body: "quota exceeded".into(),
            }),
        ],
        true,
    );
    let next = QueueClient::install(&mut model, "profile-1", vec![], edit_switch);
    if edit_switch {
        model
            .providers
            .get_mut("profile-0")
            .unwrap()
            .profile
            .edit_tool
            .profile = Some(config::EditToolConfig::ApplyPatch);
    }
    // Run admission needs each profile's verified models, which the fixture leaves empty.
    model.verification = tokio::sync::OnceCell::new_with(Some(
        model
            .providers
            .iter()
            .map(|(name, provider)| (name.clone(), Ok(provider.profile.models.clone())))
            .collect(),
    ));
    let bus = Arc::new(EventBus::new(1024));
    let mut receiver = bus.subscribe();
    let executor = Arc::new(tools::ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    let review_dir = tempfile::tempdir().unwrap();
    let review_config = storage::StorageConfig {
        db_path: review_dir.path().join("review.db"),
        ..Default::default()
    };
    let review_storage = storage::Storage::open(review_config.clone()).unwrap();
    let review_store = crate::RunStore::open(&review_config, review_storage.handle()).unwrap();
    let runtime = AgentRuntime::new(
        bus,
        executor,
        Arc::new(SwitchableModel::new(Arc::new(model))),
    )
    .with_run_store(review_store)
    .with_compaction(config::CompactionConfig {
        keep_recent_tokens: 1,
        ..config::CompactionConfig::default()
    });
    let run = runtime.delegate_background(
        Role::Worker,
        "retain the goal".into(),
        crate::RunConfig {
            interactive: true,
            ..crate::RunConfig::default()
        },
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !runtime
            .inspect_agent(run)
            .is_ok_and(|agent| agent.phase == crate::AgentRunPhase::Waiting)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // When: the next turn compacts officially on the head, which then fails over.
    runtime.send_message(run, "continue".into()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), runtime.wait(run))
        .await
        .unwrap()
        .unwrap();
    let mut reasons = Vec::new();
    // Events are emitted before the request goes out; the timeout only ends the drain.
    while let Ok(Ok(event)) =
        tokio::time::timeout(std::time::Duration::from_millis(10), receiver.recv()).await
    {
        if let event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted {
            reason,
            ..
        }) = event.kind
        {
            reasons.push(reason);
        }
    }
    // Then: the head saw its blob, and the fallback member got a text checkpoint instead.
    let head = head.lock().unwrap();
    assert_eq!(head.len(), 2);
    assert!(carries_blob(&head[1]));
    let next = next.lock().unwrap();
    // One re-summary request and the resent turn.
    assert_eq!(next.len(), 2);
    assert!(next.iter().all(|request| !carries_blob(request)));
    let resent = next.last().unwrap();
    assert!(resent.messages.iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, ContentBlock::Text { text } if text.starts_with("[COMPACTION CHECKPOINT"))
        })
    }));
    assert_eq!(
        reasons.last(),
        Some(&event_bus::CompactionReason::ModelSwitch)
    );
}

// Given: a head that fails with an HTTP error whose body carries a credential
// When: the router moves to the next member and returns the switch to the loop
// Then: the switch names the profile, model and status, and never the upstream body
#[tokio::test]
async fn a_switch_reports_the_failure_without_the_upstream_body() {
    let (model, _requests) = fixture_with(
        vec![
            Some(ProviderError::Http {
                status: 400,
                body: "bad request: token oauth-secret-0123456789".into(),
            }),
            None,
        ],
        &[],
        &[],
    );
    model.restore_route_pins("run", &[pin(0)]);
    let history = [text(MessageRole::User, "history")];
    let Err(RuntimeError::ModelSwitch { last_failure, .. }) =
        send(&model, event_bus::RequestPurpose::Agent, &history).await
    else {
        panic!("expected a switch");
    };
    assert_eq!(
        last_failure.as_deref(),
        Some("profile=profile-0 model=model-0: HTTP 400")
    );
}
