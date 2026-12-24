//! A role-chain head whose Claude subscription is not signed in is passed by before anything is
//! sent to it, and the member the run moves to keeps its prefix from then on (ADR 0030, #1947).
use super::*;

const SUBSCRIPTION_MODEL: &str = REFUSING_MODEL;

// Given: a worker chain [unset, local] whose head is a Claude subscription profile with no
//        sign-in, and a local member that answers a tool call and then a second turn
// When: the run takes two turns
// Then: the head receives nothing (it has no server at all), the run is moved to the local
//       member once with the head's reason shown on the fallback, the transcript row and one
//       warning, and every request to the local member extends the previous one (the input is
//       reused: the cache read covers the whole previous input)
#[tokio::test]
async fn a_head_that_is_not_signed_in_is_passed_by_and_the_new_prefix_is_preserved() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            read(PRIMARY_MODEL, 0),
            ScriptedResponse::text_stream("reply-1", PRIMARY_MODEL, ["first answer"]),
            ScriptedResponse::text_stream("reply-2", PRIMARY_MODEL, ["second answer"]),
        ],
        vec![PRIMARY_MODEL.into()],
    );
    let directory = tempfile::tempdir().unwrap();
    let config = Config::load_standalone_text(&format!(
        r#"
version = 3
[providers.unset]
type = "anthropic-subscription"
credential = {{ type = "keyring", service = "evorch", account = "claude" }}
models = ["{SUBSCRIPTION_MODEL}"]
default_model = "{SUBSCRIPTION_MODEL}"
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "{KEY_ENV}"
models = [{{ id = "{PRIMARY_MODEL}", enabled = true }}]
default_model = "{PRIMARY_MODEL}"
[routing.routes]
unset = [{{ profile = "unset" }}]
local = [{{ profile = "local" }}]
[agents.worker]
models = [{{ route = "unset" }}, {{ route = "local" }}]
"#,
        mock.base_url()
    ))
    .unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let mut receiver = bus.subscribe();
    let storage_config = storage::StorageConfig {
        db_path: directory.path().join("unavailable-member.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Read)).unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.path().join("user-config")),
        config: &config,
        bus,
        executor: Arc::new(executor),
        credential_store: Arc::new(
            FileCredentialStore::open(directory.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap());
    let run = runtime.delegate_background(
        Role::Worker,
        "Preserve this original goal".into(),
        RunConfig {
            interactive: true,
            ..Default::default()
        },
    );
    let mut events = Vec::new();
    let mut through = async |phase: AgentRunPhase| loop {
        let event = receiver.recv().await.unwrap();
        let reached = match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) if run_id == &run.to_string() => {
                if matches!(
                    to,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                ) {
                    assert_eq!(*to, phase, "unexpected terminal phase: {reason:?}");
                }
                *to == phase
            }
            _ => false,
        };
        events.push(event);
        if reached {
            break;
        }
    };
    through(AgentRunPhase::Waiting).await;

    // When: the next turn is asked on the member the run was moved to.
    runtime
        .send_message(run, "Continue after this boundary".into())
        .unwrap();
    through(AgentRunPhase::Done).await;

    // Then: the local member answered every request, and nothing else was asked of a server.
    let requests: Vec<_> = chat_requests(&mock)
        .into_iter()
        .filter(|request| {
            request["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty())
        })
        .collect();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(request["model"], PRIMARY_MODEL);
    }
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    assert_eq!(mock.remaining_scripts(), 0);

    // The head's reason is shown once: the fallback, its transcript row and one warning.
    let reason = event_bus::setup_required::sdk_not_set_up("unset");
    let fallbacks: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::Provider(ProviderEvent::FallbackTriggered { .. })
            )
        })
        .collect();
    let [fallback] = fallbacks.as_slice() else {
        panic!("one fallback expected: {} seen", fallbacks.len());
    };
    let EventKind::Provider(ProviderEvent::FallbackTriggered {
        from_provider,
        to_provider,
        failure,
        detail,
        ..
    }) = &fallback.kind
    else {
        unreachable!()
    };
    assert_eq!(
        (from_provider.as_str(), to_provider.as_str(), *failure),
        ("unset", "local", event_bus::ProviderFailureKind::Other)
    );
    assert_eq!(detail.as_deref(), Some(reason.as_str()));
    let row = storage::history::rows::committed(&fallback.kind, false, None)
        .expect("the fallback is a transcript row");
    let text: String = row.parts.into_iter().map(|(text, _)| text).collect();
    assert!(text.contains(&reason), "{text}");
    let warnings = events
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.severity == event_bus::DiagnosticSeverity::Warning
                        && diagnostic.code
                            == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE
                        && diagnostic.detail.contains(&reason)
            )
        })
        .count();
    assert_eq!(warnings, 1);

    // Each agent request is judged against the one before it: only the first is without a
    // predecessor, and none is flagged as a broken prefix.
    let diagnoses: Vec<_> = support::agent_diagnoses(&events)
        .into_iter()
        .map(|diagnosis| diagnosis.expect("every Agent request is diagnosed"))
        .collect();
    assert_eq!(diagnoses.len(), 3, "{diagnoses:?}");
    assert_eq!(
        diagnoses[0].outcome,
        event_bus::CacheInputOutcome::Incomparable
    );
    for diagnosis in &diagnoses[1..] {
        assert_eq!(
            diagnosis.outcome,
            event_bus::CacheInputOutcome::Stable,
            "{diagnoses:?}"
        );
    }
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                profile,
                input_tokens,
                cache_read_tokens,
                purpose: Some(event_bus::RequestPurpose::Agent),
                ..
            }) if profile.as_deref() == Some("local") => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), 3);
    assert_eq!(usage[0].1, 0, "the first request starts cold");
    for pair in usage.windows(2) {
        assert!(
            pair[1].1 >= pair[0].0,
            "the earlier input is reused: {usage:?}"
        );
    }
}
