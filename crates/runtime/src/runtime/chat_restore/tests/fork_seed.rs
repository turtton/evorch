use super::*;
use crate::ChatForkSeed;

/// Replies with the user text it was asked about and records every request.
#[derive(Default)]
struct EchoModel {
    requests: std::sync::Mutex<Vec<Vec<providers::Message>>>,
    /// The route pins every run of this model saves, as a composed model's would be.
    pins: Vec<crate::RoutePinRecord>,
}

fn user_texts(messages: &[providers::Message]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role == providers::Role::User)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            providers::ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[async_trait::async_trait]
impl AgentModel for EchoModel {
    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        messages: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.requests.lock().unwrap().push(messages.to_vec());
        let last = user_texts(messages).pop().unwrap_or_default();
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: format!("re: {last}"),
                }],
            },
            finish_reason: providers::FinishReason::Stop,
            usage: providers::Usage::default(),
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn route_pins(&self, _: &str) -> Vec<crate::RoutePinRecord> {
        self.pins.clone()
    }
}

fn chat_config() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..RunConfig::default()
    }
}

async fn next_turn(events: &mut event_bus::EventReceiver, run: RunId) -> u64 {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("turn completion")
            .expect("event bus open");
        if let event_bus::EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
            run_id,
            context_len,
        }) = event.kind
            && run_id == run.to_string()
        {
            return context_len;
        }
    }
}

/// Two completed turns on a live source chat, returning their boundaries.
async fn two_turns(fixture: &Fixture) -> (RunId, u64, u64) {
    let mut events = fixture.runtime.shared.bus.subscribe();
    let source = fixture
        .runtime
        .delegate_chat("source", Role::Worker, "first".into(), chat_config())
        .unwrap();
    let first = next_turn(&mut events, source).await;
    fixture
        .runtime
        .send_message(source, "second".into())
        .unwrap();
    let second = next_turn(&mut events, source).await;
    (source, first, second)
}

#[tokio::test]
async fn fork_seed_replays_history_only_up_to_the_completed_turn() {
    // Given: a live source chat that completed two turns.
    let model = Arc::new(EchoModel::default());
    let fixture = Fixture::with_model(model.clone());
    let (source, first, second) = two_turns(&fixture).await;
    assert!(first < second);
    // When: a new thread starts from the first turn boundary while the source still waits.
    let mut events = fixture.runtime.shared.bus.subscribe();
    let fork = fixture
        .runtime
        .delegate_chat_seeded(
            "fork",
            Role::Worker,
            "branch".into(),
            chat_config(),
            Some(ChatForkSeed {
                source_run_id: source.to_string(),
                context_len: first,
            }),
        )
        .unwrap();
    let store = fixture.runtime.shared.run_store.get().unwrap();
    assert!(
        store
            .review_lineage_edges(&fork.to_string())
            .unwrap()
            .is_empty()
    );
    let review = crate::run_store::materialize_review_context(store, fork).unwrap();
    assert_eq!(
        review
            .requests()
            .0
            .iter()
            .map(|request| request.text.as_str())
            .collect::<Vec<_>>(),
        vec!["branch"]
    );
    assert_eq!(review.lineage_run_ids, vec![fork.to_string()]);

    next_turn(&mut events, fork).await;
    // Then: the model sees the first turn and the new prompt, never the later turn.
    let request = model.requests.lock().unwrap().last().unwrap().clone();
    let texts = user_texts(&request);
    assert!(texts.iter().any(|text| text == "first"));
    assert!(texts.iter().any(|text| text == "branch"));
    assert!(!texts.iter().any(|text| text == "second"));
    let bundle = store.restore_bundle(fork).unwrap().unwrap();
    let indexed = storage::thread_index::extract_snapshot_bundle(
        &bundle,
        &secret_guard::SecretRedactor::from_env(),
    )
    .unwrap();
    assert!(indexed.blocks.iter().any(|block| block.text == "branch"));
    assert!(!indexed.blocks.iter().any(|block| block.text == "first"));
    assert!(
        indexed
            .blocks
            .iter()
            .filter_map(|block| match block.locator {
                storage::thread_index::BlockLocator::Message { ordinal, .. } => Some(ordinal),
                _ => None,
            })
            .all(|ordinal| ordinal >= first as usize)
    );
    assert_eq!(
        *fixture.runtime.entry(source).unwrap().phase_rx.borrow(),
        AgentRunPhase::Waiting
    );
}

#[tokio::test]
async fn fork_seed_rejects_a_boundary_outside_saved_history() {
    // Given: a source chat with two completed turns.
    let fixture = Fixture::with_model(Arc::new(EchoModel::default()));
    let (source, _, second) = two_turns(&fixture).await;
    // When: the seed names a boundary past the saved conversation.
    let result = fixture.runtime.delegate_chat_seeded(
        "fork",
        Role::Worker,
        "branch".into(),
        chat_config(),
        Some(ChatForkSeed {
            source_run_id: source.to_string(),
            context_len: second + 1,
        }),
    );
    // Then: the fork fails closed instead of starting from a guessed history.
    let Err(RuntimeError::RunRestoreFailed {
        reason: RunRestoreFailure::CorruptContext(cause),
        ..
    }) = result
    else {
        panic!("expected a corrupt context, got {result:?}");
    };
    assert_eq!(cause.kind(), crate::CorruptContextKind::ForkBoundary);
    assert_eq!(
        cause.to_string(),
        "fork seed boundary is outside the saved history"
    );
    assert!(std::error::Error::source(&cause).is_none());
}

#[tokio::test]
async fn fork_seed_of_an_unreadable_descriptor_keeps_the_json_error_as_its_cause() {
    // Given: a source chat whose saved descriptor is not a descriptor.
    let fixture = Fixture::with_model(Arc::new(EchoModel::default()));
    let (source, first, _) = two_turns(&fixture).await;
    // Corruption bypasses the writer, which refuses an invalid descriptor.
    rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE run_contexts SET config_json = '\"MARKER_SAVED_BODY\"', config_len = 19 WHERE run_id = ?1",
            [source.to_string()],
        )
        .unwrap();
    // When: a fork is seeded from it.
    let result = fixture.runtime.delegate_chat_seeded(
        "fork",
        Role::Worker,
        "branch".into(),
        chat_config(),
        Some(ChatForkSeed {
            source_run_id: source.to_string(),
            context_len: first,
        }),
    );
    // Then: the typed error is reachable from the top, before and after a clone.
    let error = result.unwrap_err();
    for error in [error.clone(), error] {
        let RuntimeError::RunRestoreFailed {
            reason: reason @ RunRestoreFailure::DescriptorFormatMismatch(_),
            ..
        } = &error
        else {
            panic!("expected a descriptor format mismatch, got {error:?}");
        };
        assert_eq!(
            reason.kind(),
            crate::RunRestoreFailureKind::DescriptorFormatMismatch
        );
        let mut chain = Vec::new();
        let mut next = std::error::Error::source(&error);
        while let Some(link) = next {
            chain.push(link);
            next = link.source();
        }
        assert!(chain[0].downcast_ref::<RunRestoreFailure>().is_some());
        assert!(
            chain[1]
                .downcast_ref::<crate::error::DescriptorFormatMismatch>()
                .is_some()
        );
        let json = chain[2].downcast_ref::<serde_json::Error>().unwrap();
        // The error's own text is the detail the run has always shown.
        assert!(error.to_string().ends_with(&json.to_string()));
        assert_eq!(chain.len(), 3);
    }
}

#[tokio::test]
async fn fork_seed_is_ignored_once_the_thread_has_its_own_history() {
    // Given: a fork that already saved its own first turn.
    let model = Arc::new(EchoModel::default());
    let fixture = Fixture::with_model(model.clone());
    let (source, first, _) = two_turns(&fixture).await;
    let seed = ChatForkSeed {
        source_run_id: source.to_string(),
        context_len: first,
    };
    let mut events = fixture.runtime.shared.bus.subscribe();
    let fork = fixture
        .runtime
        .delegate_chat_seeded(
            "fork",
            Role::Worker,
            "branch".into(),
            chat_config(),
            Some(seed.clone()),
        )
        .unwrap();
    next_turn(&mut events, fork).await;
    for run in [source, fork] {
        fixture.runtime.stop(run, StopScope::SelfOnly).unwrap();
        fixture.runtime.wait(run).await.unwrap();
    }
    // When: the next chat start for the thread still carries the seed.
    let next = fixture
        .runtime
        .delegate_chat_seeded(
            "fork",
            Role::Worker,
            "again".into(),
            chat_config(),
            Some(seed),
        )
        .unwrap();
    next_turn(&mut events, next).await;
    // Then: its own saved branch history is restored, not the original seed boundary.
    let request = model.requests.lock().unwrap().last().unwrap().clone();
    let texts = user_texts(&request);
    assert!(texts.iter().any(|text| text == "branch"));
    assert!(texts.iter().any(|text| text == "again"));
}

#[tokio::test]
async fn fork_seed_restates_the_current_allowed_directories() {
    // Given: a source chat told one allowed directory, told a second one in its later turn
    let model = Arc::new(EchoModel::default());
    let fixture = Fixture::with_model(model.clone());
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let (first_dir, second_dir) = (root.join("first"), root.join("second"));
    for dir in [&first_dir, &second_dir] {
        std::fs::create_dir(dir).unwrap();
    }
    let runtime = fixture
        .runtime
        .clone()
        .with_project_rules(Arc::new(crate::RulesSource::new(
            crate::ProjectTrust::Approved,
            crate::RulesSettings::from(&config::RulesConfig::default()),
            None,
            Some(root.clone()),
            None,
        )));
    runtime.set_project_allowed_directories(root.clone(), vec![first_dir.clone()]);
    let mut events = fixture.runtime.shared.bus.subscribe();
    let source = runtime
        .delegate_chat("source", Role::Worker, "first".into(), chat_config())
        .unwrap();
    let first = next_turn(&mut events, source).await;
    runtime
        .set_project_allowed_directories(root.clone(), vec![first_dir.clone(), second_dir.clone()]);
    runtime.send_message(source, "second".into()).unwrap();
    next_turn(&mut events, source).await;
    let source_texts = user_texts(&model.requests.lock().unwrap().last().unwrap().clone());
    assert!(
        source_texts
            .iter()
            .any(|text| text.contains("+ ") && text.contains("second"))
    );

    // When: a new thread forks at the first turn, before that update
    let fork = runtime
        .delegate_chat_seeded(
            "fork",
            Role::Worker,
            "branch".into(),
            chat_config(),
            Some(ChatForkSeed {
                source_run_id: source.to_string(),
                context_len: first,
            }),
        )
        .unwrap();
    next_turn(&mut events, fork).await;

    // Then: it is told the whole current list once instead of a difference it never saw
    let texts = user_texts(&model.requests.lock().unwrap().last().unwrap().clone());
    let updates: Vec<_> = texts
        .iter()
        .filter(|text| text.starts_with("[workspace update]"))
        .collect();
    assert_eq!(updates.len(), 1, "{texts:?}");
    assert!(updates[0].contains("Current allowed directories"));
    for dir in [&first_dir, &second_dir] {
        assert!(updates[0].contains(&format!("* {} (read-write)", dir.display())));
    }
}

#[tokio::test]
async fn fork_seed_refuses_a_discord_intake_source() {
    // Given: a saved conversation that carries the intake marker.
    let fixture = Fixture::with_model(Arc::new(EchoModel::default()));
    let (source, first, _) = two_turns(&fixture).await;
    let connection = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap();
    let json: String = connection
        .query_row(
            "SELECT config_json FROM run_contexts WHERE run_id = ?1",
            [source.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let mut descriptor: serde_json::Value = serde_json::from_str(&json).unwrap();
    descriptor["discord_intake"] = serde_json::json!(1);
    let marked = descriptor.to_string();
    connection
        .execute(
            "UPDATE run_contexts SET config_json = ?1, config_len = ?2 WHERE run_id = ?3",
            rusqlite::params![marked, marked.len() as i64, source.to_string()],
        )
        .unwrap();
    // When: it is used as a fork or rewind seed.
    let result = fixture.runtime.delegate_chat_seeded(
        "fork",
        Role::Worker,
        "branch".into(),
        chat_config(),
        Some(ChatForkSeed {
            source_run_id: source.to_string(),
            context_len: first,
        }),
    );
    // Then: no derived conversation starts from it, and the pre-check agrees.
    let Err(RuntimeError::RunRestoreFailed {
        reason: RunRestoreFailure::UnsupportedConfig(reason),
        ..
    }) = result
    else {
        panic!("expected a refusal, got {result:?}");
    };
    assert_eq!(reason, crate::discord_intake::REFUSED);
    assert!(
        fixture
            .runtime
            .validate_chat_fork_seed(
                &ChatForkSeed {
                    source_run_id: source.to_string(),
                    context_len: first,
                },
                Role::Worker,
            )
            .is_err()
    );
}

fn backend_pin(backend: &str) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: "@backend".into(),
        position: 0,
        profile: "claude".into(),
        model: backend.into(),
        attributes: config::ModelAttributes::default(),
    }
}

fn first_sdk_end_pin(end: usize) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: "@first-sdk-end".into(),
        position: end,
        profile: "claude".into(),
        model: String::new(),
        attributes: config::ModelAttributes::default(),
    }
}

/// Forks the first turn boundary of a source chat that saved `pins`, and says what the fork did.
/// The rule under test is the judgement from the saved metadata; that the metadata is what a
/// real SDK run saves is proved against the real runtime in `claude_agent_sdk_mixed`.
async fn fork_first_turn(pins: Vec<crate::RoutePinRecord>) -> (Result<RunId, RuntimeError>, usize) {
    let model = Arc::new(EchoModel {
        pins,
        ..EchoModel::default()
    });
    let fixture = Fixture::with_model(model.clone());
    let (source, first, _) = two_turns(&fixture).await;
    assert_eq!(first, 2, "a user message and the reply");
    let sent_before = model.requests.lock().unwrap().len();
    let forked = fixture.runtime.delegate_chat_seeded(
        "fork",
        Role::Worker,
        "branch".into(),
        chat_config(),
        Some(ChatForkSeed {
            source_run_id: source.to_string(),
            context_len: first,
        }),
    );
    (forked, sent_before)
}

// Given: a source whose first SDK response ended inside the forked part (at message 2)
// When: it is forked at its first turn boundary
// Then: the fork is refused with a reason, before anything is sent
#[tokio::test]
async fn fork_containing_the_first_sdk_response_is_refused() {
    let (forked, _) = fork_first_turn(vec![backend_pin("agent-sdk"), first_sdk_end_pin(2)]).await;
    let Err(RuntimeError::Model { reason }) = forked else {
        panic!("expected a model refusal, got {forked:?}");
    };
    assert!(reason.contains("Claude Agent SDK") && reason.contains("cannot be forked"));
}

// Given: a source whose SDK first answered after the forked part (at message 4), and a source that
//        holds an SDK pin it never used
// When: each is forked at its first turn boundary
// Then: both forks are allowed: no SDK response is in the history handed on
#[tokio::test]
async fn fork_before_the_first_sdk_response_or_with_an_unused_sdk_pin_is_allowed() {
    let (forked, _) = fork_first_turn(vec![backend_pin("agent-sdk"), first_sdk_end_pin(4)]).await;
    forked.unwrap();
    let (forked, _) = fork_first_turn(vec![backend_pin("agent-sdk")]).await;
    forked.unwrap();
}

/// [`EchoModel`] whose profile a registry can stop: it holds every run it is asked about, so
/// which runs are held is decided by the run alone.
struct StoppableEcho {
    echo: EchoModel,
    capacity: crate::ProviderCapacity,
}

#[async_trait::async_trait]
impl AgentModel for StoppableEcho {
    async fn complete(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.echo.complete(invocation, role, messages, tools).await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn initial_quota_hold(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
    ) -> Option<crate::QuotaHold> {
        self.capacity.quota_hold("test")
    }
}

async fn turn_completed(events: &mut event_bus::EventReceiver, run: RunId) {
    loop {
        if let event_bus::EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. }) =
            events.recv().await.unwrap().kind
            && run_id == run.to_string()
        {
            return;
        }
    }
}

#[tokio::test]
async fn a_forked_chat_is_not_held_back_by_a_quota_stop_but_a_fresh_chat_is() {
    // Given: a source chat with two turns, and then the profile stopped.
    let mut config = config::Config::default();
    config.providers.insert(
        "test".into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: Some(90),
            ..Default::default()
        },
    );
    let capacity = crate::ProviderCapacity::from_config(&config);
    let model = Arc::new(StoppableEcho {
        echo: EchoModel::default(),
        capacity: capacity.clone(),
    });
    let fixture = Fixture::with_model(model.clone());
    let (source, first, _) = two_turns(&fixture).await;
    let (version, _) = capacity.applied_stop_profiles();
    let stop = |stopped: bool| {
        let stops = stopped
            .then(|| ("test".to_owned(), "quota 92%".to_owned()))
            .into_iter()
            .collect();
        assert!(capacity.replace_quota_stops(version, stops));
    };
    stop(true);
    let sent = || model.echo.requests.lock().unwrap().len();
    assert_eq!(sent(), 2);

    // When: a fork starts from the source's first turn, and a fresh chat starts.
    let mut events = fixture.runtime.shared.bus.subscribe();
    let fork = fixture
        .runtime
        .delegate_chat_seeded(
            "fork",
            Role::Worker,
            "branch".into(),
            chat_config(),
            Some(ChatForkSeed {
                source_run_id: source.to_string(),
                context_len: first,
            }),
        )
        .unwrap();
    // Then: the fork inherited an answer, so it sends at once as it always did, and is never
    //       shown as held; the fresh chat, which has sent nothing, is held until the stop lifts.
    turn_completed(&mut events, fork).await;
    assert_eq!(sent(), 3);
    assert!(capacity.quota_waiting().is_empty());
    let fresh = fixture
        .runtime
        .delegate_chat("fresh", Role::Worker, "brand new".into(), chat_config())
        .unwrap();
    let mut changes = capacity.subscribe_quota_waiting();
    while !capacity.is_quota_waiting(&fresh.to_string()) {
        changes.changed().await.unwrap();
    }
    assert_eq!(sent(), 3);
    stop(false);
    turn_completed(&mut events, fresh).await;
    assert_eq!(sent(), 4);
    assert!(capacity.quota_waiting().is_empty());
}
