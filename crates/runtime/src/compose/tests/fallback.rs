use super::*;
use event_bus::{EventKind, ProviderEvent};

mod streaming;

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

pub(super) fn fixture(errors: Vec<Option<ProviderError>>) -> (RoutedModel, Vec<Requests>) {
    fixture_with_efforts(errors, &[])
}

pub(super) fn fixture_with_efforts(
    errors: Vec<Option<ProviderError>>,
    efforts: &[Option<&str>],
) -> (RoutedModel, Vec<Requests>) {
    fixture_with(errors, efforts, &[])
}

/// Like [`fixture_with_efforts`], also giving `profile-{i}`'s model the catalog window
/// `windows[i]` (with tool calling) when present.
pub(super) fn fixture_with(
    errors: Vec<Option<ProviderError>>,
    efforts: &[Option<&str>],
    windows: &[u64],
) -> (RoutedModel, Vec<Requests>) {
    let (mut model, _) = routed_model(Ok(response()), "model-a", None);
    let mut catalog = ModelCatalog::new();
    let mut profiles = Vec::new();
    let mut candidates = Vec::new();
    let mut recordings = Vec::new();
    model.providers.clear();
    for (index, error) in errors.into_iter().enumerate() {
        let name = format!("profile-{index}");
        let model_id = format!("model-{index}");
        let mut profile = profile(&model_id, &[&model_id]);
        profile.name = name.clone();
        catalog.merge_discovered(profile.models.clone());
        if let Some(window) = windows.get(index) {
            let mut entry = catalog.get(&model_id).unwrap().clone();
            entry.context_window = *window;
            entry.capabilities.tool_calling = true;
            catalog.merge_models_dev(vec![entry]);
        }
        profiles.push(profile.clone());
        candidates.push(RouteCandidateConfig {
            profile: name.clone(),
            model: None,
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        });
        let requests = Arc::new(Mutex::new(Vec::new()));
        model.providers.insert(
            name,
            ComposedProvider {
                profile,
                client: Arc::new(StubClient {
                    result: error.map_or_else(|| Ok(response()), Err),
                    requests: requests.clone(),
                }),
                auth: ProviderAuth::new(format!("secret-{index}")),
                subscription: None,
            },
        );
        recordings.push(requests);
    }
    // Without efforts every profile shares the `worker` pool; with them each profile is
    // its own chain entry carrying that entry's effort.
    let routes = if efforts.is_empty() {
        BTreeMap::from([("worker".into(), candidates)])
    } else {
        model.agents.worker.base.models = (0..candidates.len())
            .map(|index| config::ChainEntryConfig {
                when_unavailable: Default::default(),
                preset: None,
                route: format!("route-{index}"),
                reasoning_effort: efforts.get(index).copied().flatten().map(str::to_owned),
            })
            .collect();
        candidates
            .into_iter()
            .enumerate()
            .map(|(index, candidate)| (format!("route-{index}"), vec![candidate]))
            .collect()
    };
    model.router = Router::new(
        profiles,
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes,
        },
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
            .keys()
            .map(|name| (name.clone(), Ok(Vec::new())))
            .collect(),
    ));
    (model, recordings)
}

#[tokio::test]
async fn fallback_uses_each_candidates_reasoning_effort() {
    // Given: the failing primary and its fallback configure different efforts.
    let (model, requests) = fixture_with_efforts(
        vec![Some(ProviderError::Timeout), None],
        &[Some("xhigh"), Some("low")],
    );
    // When
    assert_eq!(complete(&model, "session").await, Ok(response()));
    // Then: the fallback request uses its own chain entry's effort.
    assert_eq!(
        requests[0].lock().unwrap()[0].reasoning_effort.as_deref(),
        Some("xhigh")
    );
    assert_eq!(
        requests[1].lock().unwrap()[0].reasoning_effort.as_deref(),
        Some("low")
    );
}

#[tokio::test]
async fn cooldown_is_isolated_between_runs() {
    for (error, kind, model_id, duration) in [
        (
            ProviderError::Http {
                status: 402,
                body: "quota exceeded".into(),
            },
            event_bus::ProviderFailureKind::Quota,
            None,
            Some(1_800_000),
        ),
        (
            ProviderError::Http {
                status: 401,
                body: "unauthorized".into(),
            },
            event_bus::ProviderFailureKind::Auth,
            None,
            Some(60_000),
        ),
        (
            ProviderError::RateLimited { retry_after: None },
            event_bus::ProviderFailureKind::RateLimited,
            Some("model-0".to_owned()),
            Some(30_000),
        ),
    ] {
        let (mut model, requests) = fixture(vec![Some(error), None]);
        let bus = Arc::new(EventBus::new(32));
        let mut rx = bus.subscribe();
        model.event_bus = Some(bus);
        assert_eq!(complete(&model, "run-1").await, Ok(response()));
        assert_eq!(complete(&model, "run-1").await, Ok(response()));
        assert_eq!(complete(&model, "run-2").await, Ok(response()));
        assert_eq!(
            requests[0].lock().unwrap().len(),
            2,
            "a new run retries primary"
        );
        assert_eq!(requests[1].lock().unwrap().len(), 3);
        let mut cooldowns = Vec::new();
        // All requests have completed, so their synchronous events are already queued.
        for event in rx.drain_pending_snapshot() {
            if let EventKind::Provider(ProviderEvent::CooldownStarted {
                profile,
                model,
                attributes: _,
                failure,
                cooldown_ms,
                run_id,
            }) = event.kind
            {
                cooldowns.push((profile, model, failure, cooldown_ms, run_id));
            }
        }
        assert_eq!(
            cooldowns,
            ["run-1", "run-2"].map(|run| (
                "profile-0".to_owned(),
                model_id.clone(),
                kind,
                duration,
                Some(run.to_owned())
            ))
        );
    }
}

fn auth_error(status: u16) -> ProviderError {
    ProviderError::Http {
        status,
        body: "unauthorized".into(),
    }
}

// Given: a single candidate whose first request is rejected with 401/403, then recovers
// When: the same run asks again before, just before, and exactly at the 60 s deadline
// Then: nothing is sent while paused, and the same run succeeds once the pause expires
#[tokio::test(start_paused = true)]
async fn a_recovered_auth_failure_is_selected_again_after_the_pause() {
    for status in [401, 403] {
        let (mut model, _) = fixture(vec![None]);
        let requests = switch::QueueClient::install(
            &mut model,
            "profile-0",
            vec![Err(auth_error(status)), Ok(response())],
            false,
        );

        assert!(complete(&model, "run-1").await.is_err());
        assert_eq!(requests.lock().unwrap().len(), 1);

        assert!(complete(&model, "run-1").await.is_err());
        tokio::time::advance(std::time::Duration::from_secs(59)).await;
        assert!(complete(&model, "run-1").await.is_err());
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "{status}: no request while paused"
        );

        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert_eq!(complete(&model, "run-1").await, Ok(response()));
        assert_eq!(
            requests.lock().unwrap().len(),
            2,
            "{status}: exactly one retry"
        );
    }
}

// Given: a candidate that keeps rejecting with 401
// When: the same run asks every 30 s of virtual time for five minutes
// Then: one request leaves per 60 s window, never more
#[tokio::test(start_paused = true)]
async fn a_persistent_auth_failure_is_sent_at_most_once_per_pause() {
    let (model, requests) = fixture(vec![Some(auth_error(401))]);

    let mut sent = Vec::new();
    for _ in 0..10 {
        assert!(complete(&model, "run-1").await.is_err());
        sent.push(requests[0].lock().unwrap().len());
        tokio::time::advance(std::time::Duration::from_secs(30)).await;
    }

    assert_eq!(sent, [1, 1, 2, 2, 3, 3, 4, 4, 5, 5]);
}

// Given: a primary that was paused by 401 and a fallback that took over
// When: the pause expires and the run asks again
// Then: the run stays on the fallback (primary expiry alone does not move the pin back)
#[tokio::test(start_paused = true)]
async fn an_expired_auth_pause_keeps_the_fallback_pin() {
    let (model, requests) = fixture(vec![Some(auth_error(401)), None]);
    assert_eq!(complete(&model, "run-1").await, Ok(response()));

    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    assert_eq!(complete(&model, "run-1").await, Ok(response()));

    assert_eq!(requests[0].lock().unwrap().len(), 1);
    assert_eq!(requests[1].lock().unwrap().len(), 2);
}

#[tokio::test]
async fn runless_selection_ignores_another_runs_cooldown() {
    let (model, _) = fixture_with_efforts(
        vec![
            Some(ProviderError::Http {
                status: 401,
                body: "auth".into(),
            }),
            None,
        ],
        &[Some("high"), Some("low")],
    );
    assert_eq!(complete(&model, "run-1").await, Ok(response()));
    let before = model.health_by_run.lock().unwrap().len();
    assert_eq!(
        model.selected_model(Role::Worker, None),
        "profile-0/model-0"
    );
    assert_eq!(
        model.chain_models(Role::Worker, None),
        vec!["profile-0/model-0", "profile-1/model-1"]
    );
    assert_eq!(
        model
            .selected_reasoning_effort(Role::Worker, None)
            .as_deref(),
        Some("high")
    );
    assert_eq!(
        model.selected_model_for_run("preview", Role::Worker, None),
        "profile-0/model-0"
    );
    assert_eq!(model.health_by_run.lock().unwrap().len(), before);
}

#[tokio::test]
async fn quota_and_auth_block_the_profile_but_rate_limit_only_blocks_the_model() {
    for (failure, primary_attempts) in [
        (
            ProviderError::Http {
                status: 402,
                body: "quota".into(),
            },
            1,
        ),
        (
            ProviderError::Http {
                status: 401,
                body: "auth".into(),
            },
            1,
        ),
        (ProviderError::RateLimited { retry_after: None }, 2),
    ] {
        let (mut model, requests) = fixture(vec![Some(failure), None]);
        let mut profiles: Vec<_> = model
            .providers
            .values()
            .map(|p| p.profile.clone())
            .collect();
        profiles[0].models.push("alternate".into());
        let mut catalog = model.router.catalog().clone();
        catalog.merge_discovered(vec!["alternate".into()]);
        model.router = Router::new(
            profiles,
            &RoutingConfig {
                routes: BTreeMap::from([(
                    "worker".into(),
                    vec![
                        RouteCandidateConfig {
                            profile: "profile-0".into(),
                            model: Some("model-0".into()),
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        },
                        RouteCandidateConfig {
                            profile: "profile-0".into(),
                            model: Some("alternate".into()),
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        },
                        RouteCandidateConfig {
                            profile: "profile-1".into(),
                            model: None,
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        },
                    ],
                )]),
                ..Default::default()
            },
            catalog,
        )
        .unwrap();
        model.tool_router = model
            .router
            .clone()
            .requiring_capability(Capability::ToolCalling);
        assert_eq!(complete(&model, "run").await, Ok(response()));
        assert_eq!(requests[0].lock().unwrap().len(), primary_attempts);
        assert_eq!(requests[1].lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn fallback_repins_affinity_and_preserves_request_when_primary_fails() {
    // Given
    let (model, requests) = fixture(vec![Some(ProviderError::Timeout), None]);
    // When
    assert_eq!(complete(&model, "session").await, Ok(response()));
    // Then
    let (_, choice) = model
        .resolve_binding(
            &AgentInvocationContext {
                run_id: "session".into(),
                ..Default::default()
            },
            Role::Worker,
            false,
        )
        .unwrap();
    assert_eq!(
        choice.chain.member(choice.position).target.profile,
        "profile-1"
    );
    let mut first = requests[0].lock().unwrap()[0].clone();
    first.model = "model-1".into();
    first.responses_replay.as_mut().unwrap().route_model = "model-1".into();
    assert_eq!(requests[1].lock().unwrap()[0], first);
    assert_eq!(complete(&model, "session").await, Ok(response()));
    assert_eq!(requests[0].lock().unwrap().len(), 1);
    assert_eq!(requests[1].lock().unwrap().len(), 2);
}

#[tokio::test]
async fn fallback_emits_from_to_on_streaming_and_nonstreaming_paths() {
    for streaming in [false, true] {
        // Given: the runtime bus receives each fallback exactly once.
        let (mut model, requests) = fixture(vec![
            Some(ProviderError::RateLimited { retry_after: None }),
            None,
        ]);
        let bus = Arc::new(EventBus::new(32));
        let mut rx = bus.subscribe();
        model.event_bus = Some(bus.clone());
        let invocation = AgentInvocationContext {
            summary_stage: Default::default(),
            video_history: Default::default(),
            sdk_boundary: None,
            model_system_destination: None,
            review_basis: None,
            btw: None,
            cache_observation: None,
            attempts: None,
            turn: Some(providers::RequestTurnContext {
                origin: Some("human".into()),
                prompt_index: Some(7),
                turn_index: Some(7),
                parent_subagent_id: Some("parent-run".into()),
                ..providers::RequestTurnContext::unattributed(true)
            }),
            run_id: "session".into(),
            category: None,
            model_preference: None,
            purpose: Default::default(),
        };
        // When
        let result = model
            .complete_request(
                &invocation,
                Role::Worker,
                &[],
                &[],
                streaming.then_some(bus.as_ref()),
                None,
                None,
                None,
            )
            .await;
        // Then
        assert_eq!(result, Ok(response()));
        for provider_requests in requests {
            for request in provider_requests.lock().unwrap().iter() {
                assert_eq!(request.observation.as_ref().unwrap().turn, invocation.turn);
            }
        }
        let cooldown = rx.recv().await.unwrap();
        assert!(
            matches!(cooldown.kind, EventKind::Provider(ProviderEvent::CooldownStarted {
            profile, model, ..
        }) if profile == "profile-0" && model.as_deref() == Some("model-0"))
        );
        let event = rx.recv().await.unwrap();
        assert!(
            matches!(event.kind, EventKind::Provider(ProviderEvent::FallbackTriggered {
            from_provider, from_model, to_provider, to_model, session_id, ..
        }) if from_provider == "profile-0" && from_model.as_deref() == Some("model-0")
            && to_provider == "profile-1" && to_model == "model-1" && session_id == "session")
        );
        assert!(rx.drain_pending_snapshot().is_empty());
    }
}

#[tokio::test]
async fn fallback_classifies_direct_and_exhausted_failures() {
    for status in [400, 401, 402, 403, 404, 408, 429, 500, 503, 599] {
        for wrapped in [false, true] {
            // Given
            let error = ProviderError::Http {
                status,
                body: "failure".into(),
            };
            let error = if wrapped {
                ProviderError::RetriesExhausted {
                    attempts: 3,
                    last: Box::new(error),
                }
            } else {
                error
            };
            let (model, requests) = fixture(vec![Some(error), None]);
            // When
            let result = complete(&model, "session").await;
            // Then
            // Auth failures and exhausted quota leave this candidate unusable, so try another.
            let eligible = matches!(status, 400 | 401 | 402 | 403 | 408 | 429 | 500..=599);
            assert_eq!(
                result.is_ok(),
                eligible,
                "status={status}, wrapped={wrapped}"
            );
            assert_eq!(requests[1].lock().unwrap().len(), usize::from(eligible));
        }
    }
}

#[tokio::test]
async fn exhaustion_lists_every_attempt_with_redacted_errors() {
    // Given
    let (model, requests) = fixture(vec![
        Some(ProviderError::Timeout),
        Some(ProviderError::Transport {
            message: "bad secret-1".into(),
        }),
        Some(ProviderError::Http {
            status: 503,
            body: "unavailable".into(),
        }),
    ]);
    // When
    let error = complete(&model, "session").await.unwrap_err().to_string();
    // Then: each member is tried once, and the origin's transient timeout is retried last.
    for (index, requests) in requests.iter().enumerate() {
        assert!(
            error.contains(&format!("profile=profile-{index} model=model-{index}:")),
            "{error}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            if index == 0 { 2 } else { 1 }
        );
    }
    assert!(error.contains("timed out") && error.contains("bad ***") && error.contains("503"));
    assert!(!error.contains("secret-1"));
}

#[tokio::test]
async fn explicit_preference_never_falls_back_on_timeout() {
    // Given
    let (model, requests) = fixture(vec![Some(ProviderError::Timeout), None]);
    let invocation = AgentInvocationContext {
        summary_stage: Default::default(),
        video_history: Default::default(),
        sdk_boundary: None,
        model_system_destination: None,
        review_basis: None,
        btw: None,
        attempts: None,
        turn: None,
        run_id: "session".into(),
        category: None,
        model_preference: Some(crate::ModelPreference {
            profile: "profile-0".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        purpose: Default::default(),
        cache_observation: None,
    };
    // When
    let result = model.complete(&invocation, Role::Worker, &[], &[]).await;
    // Then
    assert!(result.is_err());
    assert!(requests[1].lock().unwrap().is_empty());
}

#[tokio::test]
async fn explicit_preference_never_falls_back_on_http_400() {
    let (model, requests) = fixture(vec![
        Some(ProviderError::Http {
            status: 400,
            body: "model not available for client".into(),
        }),
        None,
    ]);
    let invocation = AgentInvocationContext {
        summary_stage: Default::default(),
        video_history: Default::default(),
        sdk_boundary: None,
        model_system_destination: None,
        review_basis: None,
        btw: None,
        attempts: None,
        turn: None,
        run_id: "session".into(),
        category: None,
        model_preference: Some(crate::ModelPreference {
            profile: "profile-0".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        purpose: Default::default(),
        cache_observation: None,
    };
    let result = model.complete(&invocation, Role::Worker, &[], &[]).await;
    assert!(result.is_err());
    assert_eq!(requests[0].lock().unwrap().len(), 1);
    assert!(requests[1].lock().unwrap().is_empty());
}

#[tokio::test]
async fn fallback_exhausts_without_attempting_other_logical_routes() {
    // Given
    let (mut model, requests) = fixture(vec![
        Some(ProviderError::Timeout),
        Some(ProviderError::Timeout),
        Some(ProviderError::Timeout),
    ]);
    model.router = Router::new(
        model
            .providers
            .values()
            .map(|p| p.profile.clone())
            .collect(),
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([
                (
                    "worker".into(),
                    vec![RouteCandidateConfig {
                        profile: "profile-0".into(),
                        model: None,
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }],
                ),
                (
                    "other".into(),
                    vec![
                        RouteCandidateConfig {
                            profile: "profile-1".into(),
                            model: None,
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        },
                        RouteCandidateConfig {
                            profile: "profile-2".into(),
                            model: None,
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        },
                    ],
                ),
            ]),
        },
        model.router.catalog().clone(),
    )
    .unwrap();
    // When
    let error = complete(&model, "session").await.unwrap_err().to_string();
    // Then
    assert!(
        error.contains("profile=profile-0 model=model-0:"),
        "{error}"
    );
    // The transient origin is retried once at the end of the cycle; other routes never run.
    assert_eq!(requests[0].lock().unwrap().len(), 2);
    for index in [1, 2] {
        assert!(requests[index].lock().unwrap().is_empty());
        assert!(!error.contains(&format!("profile-{index}")), "{error}");
    }
}

#[tokio::test]
async fn failing_route_pool_falls_back_to_the_next_chain_entry() {
    // Given: the first chain entry's route has two profiles that both fail with what a
    // Cursor Connect `internal` end frame becomes, and the second entry's route succeeds.
    let connect_internal = || ProviderError::Http {
        status: 500,
        body: "Cursor Connect request failed (code internal)".into(),
    };
    let (mut model, requests) = fixture(vec![
        Some(connect_internal()),
        Some(connect_internal()),
        None,
    ]);
    let candidate = |profile: &str| RouteCandidateConfig {
        profile: profile.into(),
        model: None,
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    };
    model.agents.worker.base.models = ["route-a", "route-b"]
        .map(|route| config::ChainEntryConfig {
            when_unavailable: Default::default(),
            preset: None,
            route: route.into(),
            reasoning_effort: None,
        })
        .into();
    model.router = Router::new(
        model
            .providers
            .values()
            .map(|p| p.profile.clone())
            .collect(),
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([
                (
                    "route-a".into(),
                    vec![candidate("profile-0"), candidate("profile-1")],
                ),
                ("route-b".into(), vec![candidate("profile-2")]),
            ]),
        },
        model.router.catalog().clone(),
    )
    .unwrap();
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
    // When
    let result = complete(&model, "session").await;
    // Then: both profiles of the first route are tried once, then the second route answers.
    assert_eq!(result, Ok(response()));
    for requests in &requests {
        assert_eq!(requests.lock().unwrap().len(), 1);
    }
}

/// A client of a backend that cannot carry some reasoning effort: it refuses the effort before
/// anything is sent (`effort_refusal`), and otherwise answers like [`StubClient`].
#[derive(Clone)]
pub(super) struct EffortRefusing {
    inner: StubClient,
    /// The one effort it refuses; `None` refuses every request, whatever its effort.
    refuses: Option<&'static str>,
}

impl EffortRefusing {
    /// Replaces the client of `profile`; the returned log records what is sent to it.
    pub(super) fn install(
        model: &mut RoutedModel,
        profile: &str,
        refuses: Option<&'static str>,
        result: Result<ChatResponse, ProviderError>,
    ) -> Requests {
        let requests = Requests::default();
        model.providers.get_mut(profile).unwrap().client = Arc::new(Self {
            inner: StubClient {
                result,
                requests: requests.clone(),
            },
            refuses,
        });
        requests
    }
}

#[async_trait]
impl ProviderClient for EffortRefusing {
    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    fn effort_refusal(&self, model: &str, effort: Option<&str>) -> Option<String> {
        match self.refuses {
            Some(level) if effort != Some(level) => None,
            _ => Some(format!(
                "stub backend: the reasoning effort {effort:?} cannot be honoured for {model}"
            )),
        }
    }

    async fn supports_tool_choice_none(&self, request: &ChatRequest) -> bool {
        self.inner.supports_tool_choice_none(request).await
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        self.inner.send(auth, request).await
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        self.inner.stream(auth, request).await
    }
}

fn fallback_events(
    rx: &mut event_bus::EventReceiver,
) -> (Vec<event_bus::DiagnosticEvent>, Vec<EventKind>) {
    let mut diagnostics = Vec::new();
    let mut provider = Vec::new();
    for event in rx.drain_pending_snapshot() {
        match event.kind {
            EventKind::Diagnostic(diagnostic) => diagnostics.push(diagnostic),
            kind @ EventKind::Provider(_) => provider.push(kind),
            _ => {}
        }
    }
    (diagnostics, provider)
}

#[tokio::test]
async fn a_member_that_cannot_carry_its_effort_is_skipped_unsent() {
    // Given: the head's backend cannot carry its "high", the next member asks for "low"; the
    // clients are wrapped as in production.
    let (mut model, requests) =
        fixture_with_efforts(vec![None, None], &[Some("high"), Some("low")]);
    let refused = EffortRefusing::install(&mut model, "profile-0", Some("high"), Ok(response()));
    let mut model = model.with_capacity(crate::ProviderCapacity::new());
    let bus = Arc::new(EventBus::new(64));
    let mut rx = bus.subscribe();
    model.event_bus = Some(bus);
    // When
    assert_eq!(complete(&model, "session").await, Ok(response()));
    // Then: nothing reached the head, and the next member got its own effort.
    assert!(refused.lock().unwrap().is_empty());
    let efforts: Vec<_> = requests[1]
        .lock()
        .unwrap()
        .iter()
        .map(|sent| sent.reasoning_effort.clone())
        .collect();
    assert_eq!(efforts, [Some("low".to_owned())]);
    let (diagnostics, provider) = fallback_events(&mut rx);
    let [unavailable] = diagnostics.as_slice() else {
        panic!("expected one diagnostic, got {diagnostics:?}");
    };
    assert_eq!(
        unavailable.code,
        event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE
    );
    assert_eq!(unavailable.severity, event_bus::DiagnosticSeverity::Warning);
    assert!(unavailable.detail.contains("profile=profile-0"));
    assert!(unavailable.detail.contains("unsupported: stub backend"));
    let [
        EventKind::Provider(ProviderEvent::FallbackTriggered {
            from_provider,
            to_provider,
            failure,
            ..
        }),
    ] = provider.as_slice()
    else {
        panic!("expected exactly one fallback and no cooldown, got {provider:?}");
    };
    assert_eq!(
        (from_provider.as_str(), to_provider.as_str(), *failure),
        (
            "profile-0",
            "profile-1",
            event_bus::ProviderFailureKind::Other
        )
    );
    // When: the same run sends again.
    assert_eq!(complete(&model, "session").await, Ok(response()));
    // Then: the pin moved, so the head is not judged and skipped again.
    assert!(refused.lock().unwrap().is_empty());
    assert_eq!(requests[1].lock().unwrap().len(), 2);
    let (diagnostics, provider) = fallback_events(&mut rx);
    assert!(diagnostics.is_empty() && provider.is_empty());
}

#[tokio::test]
async fn a_send_time_request_error_still_does_not_fall_back() {
    // The classification is not by text: the effort refusal's own wording, sent as a request
    // error, ends the run like any other.
    for detail in [
        "connection reset",
        "Claude Agent SDK backend: the reasoning effort \"high\" cannot be honoured for model-0",
    ] {
        // Given: nothing is refused before the send, and the send fails with a request error.
        let (model, requests) = fixture_with_efforts(
            vec![Some(ProviderError::Request(detail.into())), None],
            &[Some("high"), Some("low")],
        );
        // When
        let result = complete(&model, "session").await;
        // Then
        assert!(result.is_err(), "{detail}");
        assert_eq!(requests[0].lock().unwrap().len(), 1);
        assert!(requests[1].lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn explicit_preference_never_falls_back_on_an_effort_refusal() {
    // Given: an explicit selection of the head with an effort its backend cannot carry.
    let (mut model, requests) =
        fixture_with_efforts(vec![None, None], &[Some("high"), Some("low")]);
    let refused = EffortRefusing::install(&mut model, "profile-0", Some("high"), Ok(response()));
    let invocation = AgentInvocationContext {
        run_id: "session".into(),
        model_preference: Some(crate::ModelPreference {
            profile: "profile-0".into(),
            model: None,
            reasoning_effort: Some("high".into()),
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    };
    // When
    let result = model.complete(&invocation, Role::Worker, &[], &[]).await;
    // Then: the run is refused with the reason, and nothing was sent to any member.
    let Err(RuntimeError::Model { reason }) = result else {
        panic!("expected a model error, got {result:?}");
    };
    assert!(reason.contains("profile=profile-0"), "{reason}");
    assert!(reason.contains("stub backend"), "{reason}");
    assert!(refused.lock().unwrap().is_empty());
    assert!(requests[1].lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_summary_keeps_its_use_refusal_and_moves_to_no_other_member() {
    // Given: the head refuses every effort, and answers a compaction request with the SDK's
    // refusal of that use.
    let (mut model, requests) =
        fixture_with_efforts(vec![None, None], &[Some("high"), Some("low")]);
    let refused = EffortRefusing::install(
        &mut model,
        "profile-0",
        None,
        Err(ProviderError::Request(
            "Claude Agent SDK backend: it serves a run's own inference only, not compaction requests"
                .into(),
        )),
    );
    let bus = Arc::new(EventBus::new(64));
    let mut rx = bus.subscribe();
    model.event_bus = Some(bus);
    // When
    let result = model
        .complete(
            &AgentInvocationContext {
                run_id: "session".into(),
                purpose: event_bus::RequestPurpose::Compaction,
                ..Default::default()
            },
            Role::Worker,
            &[],
            &[],
        )
        .await;
    // Then: the use refusal of its own send ends it; the effort is not judged for this use.
    let Err(RuntimeError::Model { reason }) = result else {
        panic!("expected a model error, got {result:?}");
    };
    assert!(reason.contains("not compaction requests"), "{reason}");
    assert_eq!(refused.lock().unwrap().len(), 1);
    assert!(requests[1].lock().unwrap().is_empty());
    let (diagnostics, provider) = fallback_events(&mut rx);
    assert!(diagnostics.is_empty() && provider.is_empty());
}
