//! `providers.<name>.max_concurrent_requests` is not a cache boundary. A request that waits
//! for a slot, and a new run that starts on the next member because its first one is full,
//! both keep what the provider already received: the sent prefix, tools and settings of the
//! member in use, and the cache reuse reported on the turns after the wait.
//!
//! The provider is the production wire with the shared input-derived cache fixture. Waits are
//! event-driven: the registry announces a waiting run on the bus, and the test releases the
//! slot it holds only after that.
use event_bus::{EventKind, LifecycleEvent};
use runtime::ProviderCapacity;
use serde_json::Value;

use super::*;

const SMALL_OUTPUT: u64 = 8_192;

/// A model id of the GPT family, which gets `family-gpt.md`; `cache::MODEL` gets
/// `family-generic.md`.
const GPT_MODEL: &str = "gpt-6.1-sol";
const GENERIC_MARK: &str = "GENERIC-FAMILY-MARK";
const GPT_MARK: &str = "GPT-FAMILY-MARK";

struct Setup {
    core: BootstrappedHost,
    provider: cache::Provider,
    capacity: ProviderCapacity,
    provider_events: event_bus::EventReceiver,
    harness: cache::Harness,
    _project: cache::Project,
}

/// A running core whose models are composed over `config` with a registry the test owns.
async fn open(subscription: bool, shape: impl FnOnce(&mut config::Config)) -> Setup {
    let provider = cache::Provider::new(subscription).await;
    open_with(provider, &[], shape).await
}

/// [`open`] over a given provider mock, with user preset files (`family-*.md`) written before
/// the core starts.
async fn open_with(
    provider: cache::Provider,
    presets: &[(&str, &str)],
    shape: impl FnOnce(&mut config::Config),
) -> Setup {
    let project = cache::Project::new();
    let mut config = cache::configuration(&provider);
    shape(&mut config);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(user.join("presets")).unwrap();
    for (name, text) in presets {
        std::fs::write(user.join("presets").join(name), text).unwrap();
    }
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
    for thread in ["t1", "t2", "t3"] {
        document.sidebar.threads.push(ThreadRecord::new(
            StateThread::new(thread),
            StateProject::new("p"),
            thread,
        ));
    }
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    project
        .secrets
        .set(
            "claude",
            &sandbox::Secret::from(
                serde_json::json!({
                    "access_token": "fixture-mcp-token",
                    "refresh_token": "fixture-refresh",
                    "expires_at": 4_102_444_800u64
                })
                .to_string(),
            ),
        )
        .unwrap();
    let provider_bus = Arc::new(event_bus::EventBus::new(4096));
    let provider_events = provider_bus.subscribe();
    let capacity = ProviderCapacity::from_config(&config);
    let model = workbench_host::bootstrap::models::compose_production_model_shared(
        &config,
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus,
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
        capacity.clone(),
    )
    .unwrap();
    let core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user,
            project_root: root,
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model,
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let harness = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };
    Setup {
        core,
        provider,
        capacity,
        provider_events,
        harness,
        _project: project,
    }
}

impl Setup {
    /// Starts a chat in `thread`; `number` makes the submission distinct and `profile`, when
    /// given, names the profile the user picked for it.
    fn start_chat(&self, thread: &str, number: u8, profile: Option<&str>) -> runtime::RunId {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            submission_id: SubmissionId::new(format!(
                "00000000-0000-4000-8000-00000000001{number}"
            ))
            .unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: profile.map(|profile| {
                serde_json::from_value(serde_json::json!({ "profile": profile })).unwrap()
            }),
            fork_seed: None,
            thread_review: None,
        };
        let mut host = self.core.host.lock().unwrap();
        host.reserve_new_chat_thread(&send).unwrap();
        host.handle_command(
            Command::Conversation(
                workbench_protocol::namespaces::ConversationCommand::SendChat(send),
            ),
            local_desktop(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap()
    }

    /// Returns once the registry has announced that `run` waits for a slot.
    async fn waiting(&mut self, run: runtime::RunId) {
        let id = run.to_string();
        loop {
            let event = self.harness.receiver.recv().await.unwrap();
            if matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::RunProgress { run_id, .. })
                if run_id == &id && self.capacity.is_waiting(&id))
            {
                return;
            }
        }
    }

    async fn turn_done(&mut self, run: runtime::RunId) {
        cache::through(&mut self.harness.receiver, run, AgentRunPhase::Waiting).await;
    }

    async fn completions(&mut self, expected: usize) -> Vec<event_bus::Event> {
        let mut completions = Vec::new();
        while completions.len() < expected {
            let event = self.provider_events.recv().await.unwrap();
            if matches!(
                event.kind,
                EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
            ) {
                completions.push(event);
            }
        }
        completions
    }

    async fn finish(mut self, run: runtime::RunId) {
        self.core
            .runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        self.core.runtime.wait(run).await.unwrap();
        self.core.shutdown().await.unwrap();
    }
}

fn output_tokens(request: &Value) -> Option<u64> {
    request
        .get("max_completion_tokens")
        .or_else(|| request.get("max_tokens"))
        .and_then(Value::as_u64)
}

/// The tool names a request offers, in order, for either wire.
fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    tool["function"]["name"]
                        .as_str()
                        .or_else(|| tool["name"].as_str())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The system input of a request: the first chat message, or the Anthropic `system` field,
/// with the thread-specific scratch directory it names made the same for every thread.
fn system_of(request: &Value) -> String {
    let system = request
        .get("system")
        .cloned()
        .unwrap_or_else(|| request["messages"][0].clone());
    ["t1", "t2", "t3"]
        .iter()
        .fold(system.to_string(), |text, thread| {
            text.replace(&format!("/{thread}."), "/thread.")
        })
}

/// Every tool result a request carries, in order, as the wire holds it (without the cache
/// marker Anthropic requests move forward from turn to turn).
fn tool_results(request: &Value) -> Vec<Value> {
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    messages
        .into_iter()
        .flat_map(|message| {
            if message["role"] == "tool" {
                return vec![message];
            }
            message["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| block["type"] == "tool_result")
                        .cloned()
                        .map(|mut block| {
                            block
                                .as_object_mut()
                                .map(|fields| fields.remove("cache_control"));
                            block
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect()
}

// Given: a follow-up of a run that has already sent, including a tool result, while its
// profile's only slot is held.
// When: the follow-up waits and then goes out when the slot is returned, and a third turn follows.
// Then: nothing was sent while it waited; every request extends the previous one with the same
// tools; the tool results already sent are carried unchanged; whatever the wire says about the
// session stays the same; and the whole earlier input is cached on the turns after the wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_that_waits_for_its_slot_keeps_the_sent_prefix_and_the_cache_reuse() {
    for subscription in [false, true] {
        let mut setup = open(subscription, |config| {
            config
                .providers
                .get_mut("fixture")
                .unwrap()
                .max_concurrent_requests = std::num::NonZeroU32::new(1);
        })
        .await;
        setup
            .provider
            .enqueue(vec![cache::call(cache::READ), cache::answer()]);
        let run = setup.start_chat("t1", 1, None);
        setup.turn_done(run).await;
        assert_eq!(setup.provider.requests().len(), 2);
        assert_eq!(setup.capacity.in_use("fixture"), 0);

        let held = setup
            .capacity
            .try_acquire("fixture")
            .expect("the slot is free");
        setup
            .provider
            .enqueue(vec![cache::call(cache::READ), cache::answer()]);
        setup
            .core
            .runtime
            .send_message(run, "Continue after the wait".into())
            .unwrap();
        setup.waiting(run).await;
        assert_eq!(
            setup.provider.requests().len(),
            2,
            "the follow-up must not be sent while its profile is full"
        );
        drop(held);
        setup.turn_done(run).await;

        setup
            .provider
            .enqueue(vec![cache::call(cache::READ), cache::answer()]);
        setup
            .core
            .runtime
            .send_message(run, "And once more".into())
            .unwrap();
        setup.turn_done(run).await;

        let requests = setup.provider.requests();
        assert_eq!(requests.len(), 6);
        cache::assert_frozen(&setup.provider, &requests);
        let first_results = tool_results(&requests[1]);
        assert!(!first_results.is_empty(), "the first turn ran a tool");
        for request in &requests[2..] {
            assert_eq!(
                &tool_results(request)[..first_results.len()],
                first_results.as_slice(),
                "a tool result already sent is carried unchanged"
            );
        }
        assert_eq!(tool_results(&requests[5]).len(), 3);
        for request in &requests[1..] {
            assert_eq!(
                request["metadata"], requests[0]["metadata"],
                "session identity"
            );
        }
        let completions = setup.completions(6).await;
        cache::assert_usage_reuse(&completions, 6);
        assert_eq!(setup.capacity.in_use("fixture"), 0);
        setup.provider.assert_drained();
        setup.finish(run).await;
    }
}

// Given: a subscription profile (SDK-capable by its configuration) with a limit of one slot, which
// the test holds; run B has a follow-up waiting for it and run C then starts and waits too.
// When: the slot is returned.
// Then: the requests reach the provider in the order they began to wait, B's follow-up and then
// C's first request, and both runs finish their turn, whichever of the two reports first.
#[tokio::test(flavor = "multi_thread")]
async fn requests_waiting_on_an_sdk_capable_profile_reach_the_provider_in_arrival_order() {
    let mut setup = open(true, |config| {
        config
            .providers
            .get_mut("fixture")
            .unwrap()
            .max_concurrent_requests = std::num::NonZeroU32::new(1);
    })
    .await;
    assert!(
        setup.capacity.serves_in_order("fixture"),
        "a subscription profile over Anthropic Messages hands out its slots in order"
    );
    setup.provider.enqueue(vec![cache::answer()]);
    let run_b = setup.start_chat("t1", 1, None);
    setup.turn_done(run_b).await;
    assert_eq!(setup.provider.requests().len(), 1);

    let held = setup
        .capacity
        .try_acquire("fixture")
        .expect("the slot is free");
    setup
        .provider
        .enqueue(vec![cache::answer(), cache::answer()]);
    setup
        .core
        .runtime
        .send_message(run_b, "B-AFTER-WAIT".into())
        .unwrap();
    setup.waiting(run_b).await;
    let run_c = setup.start_chat("t2", 2, None);
    setup.waiting(run_c).await;
    assert_eq!(
        setup.provider.requests().len(),
        1,
        "nothing is sent while the profile is full"
    );

    drop(held);
    let (id_b, id_c) = (run_b.to_string(), run_c.to_string());
    let (mut b_done, mut c_done) = (false, false);
    while !(b_done && c_done) {
        let event = setup.harness.receiver.recv().await.unwrap();
        let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
        else {
            continue;
        };
        let done = if run_id == &id_b {
            &mut b_done
        } else if run_id == &id_c {
            &mut c_done
        } else {
            continue;
        };
        match to {
            AgentRunPhase::Waiting => *done = true,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                panic!("run {run_id} ended instead of finishing its turn: {event:?}")
            }
            _ => {}
        }
    }

    let requests = setup.provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[1].to_string().contains("B-AFTER-WAIT"),
        "the first request after the slot returned is B's follow-up"
    );
    assert!(
        !requests[2].to_string().contains("B-AFTER-WAIT"),
        "the next one is C's first request"
    );
    assert_eq!(setup.capacity.in_use("fixture"), 0);
    setup.provider.assert_drained();
    setup
        .core
        .runtime
        .stop(run_c, runtime::StopScope::SelfOnly)
        .unwrap();
    setup.core.runtime.wait(run_c).await.unwrap();
    setup.finish(run_b).await;
}

// Given: a pool [fixture, other] whose first member is full; `other` differs from `fixture` in
// its model family (so its System carries `family-gpt.md` rather than `family-generic.md`),
// its output limit and its file-editing tool, so the two are told apart on the wire.
// When: a new run starts, a control run is sent to `other` explicitly, and after `fixture` is
// free again the first run takes two more turns and a third run starts.
// Then: the first request of the new run is the one an explicit `other` run sends (same System,
// same tools in the same order, same settings) and not what `fixture` sends; the next turns stay
// on `other` with that request as their prefix; the cache is reused turn after turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_run_that_starts_on_the_next_member_sends_that_members_input_and_keeps_it() {
    let provider = cache::Provider::Api(
        mock_openai::StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![],
            vec![cache::MODEL.into(), GPT_MODEL.into()],
        ),
    );
    let mut setup =
        open_with(
            provider,
            &[
                ("family-generic.md", &format!("{GENERIC_MARK}\n")),
                ("family-gpt.md", &format!("{GPT_MARK}\n")),
            ],
            |config| {
                config
                    .providers
                    .get_mut("fixture")
                    .unwrap()
                    .max_concurrent_requests = std::num::NonZeroU32::new(1);
                let mut other = config.providers["fixture"].clone();
                other.max_concurrent_requests = None;
                other.edit_tool = Some(config::EditToolConfig::ApplyPatch);
                other.models = vec![config::ModelEntryConfig::enabled(GPT_MODEL)];
                other.default_model = GPT_MODEL.into();
                other.models[0].preset = Some("small".into());
                config.providers.insert("other".into(), other);
                config.model_presets.insert(
                    "small".into(),
                    config::ModelPresetConfig {
                        max_output_tokens: Some(SMALL_OUTPUT),
                        ..Default::default()
                    },
                );
                config.routing.routes.get_mut("worker").unwrap().push(
                    config::RouteCandidateConfig {
                        profile: "other".into(),
                        ..Default::default()
                    },
                );
            },
        )
        .await;
    let held = setup
        .capacity
        .try_acquire("fixture")
        .expect("the slot is free");

    setup.provider.enqueue(vec![cache::answer()]);
    let run = setup.start_chat("t1", 1, None);
    setup.turn_done(run).await;
    assert!(!setup.capacity.is_waiting(&run.to_string()));

    setup.provider.enqueue(vec![cache::answer()]);
    let control = setup.start_chat("t2", 2, Some("other"));
    setup.turn_done(control).await;

    drop(held);
    for text in ["Continue after the first member freed up", "And once more"] {
        setup.provider.enqueue(vec![cache::answer()]);
        setup.core.runtime.send_message(run, text.into()).unwrap();
        setup.turn_done(run).await;
    }

    setup.provider.enqueue(vec![cache::answer()]);
    let on_first = setup.start_chat("t3", 3, None);
    setup.turn_done(on_first).await;

    let requests = setup.provider.requests();
    assert_eq!(requests.len(), 5);
    let (chosen, explicit, follow_up, last, fixture) = (
        &requests[0],
        &requests[1],
        &requests[2],
        &requests[3],
        &requests[4],
    );
    assert_eq!(system_of(chosen), system_of(explicit), "System of `other`");
    assert_eq!(tool_names(chosen), tool_names(explicit), "tools of `other`");
    assert_eq!(
        chosen["tools"], explicit["tools"],
        "tool schemas of `other`"
    );
    assert_eq!(output_tokens(chosen), Some(SMALL_OUTPUT));
    assert_eq!(output_tokens(explicit), Some(SMALL_OUTPUT));
    assert!(tool_names(chosen).iter().any(|name| name == "apply_patch"));
    assert!(!tool_names(chosen).iter().any(|name| name == "edit"));
    assert!(tool_names(fixture).iter().any(|name| name == "edit"));
    assert_ne!(
        tool_names(chosen),
        tool_names(fixture),
        "`fixture` offers other tools, so the first wire was `other`'s"
    );
    assert_ne!(output_tokens(fixture), Some(SMALL_OUTPUT));

    // The System of the first wire is `other`'s: its family section is there and `fixture`'s
    // is not; the run on `fixture` shows the reverse, so the markers tell the members apart.
    for (name, request) in [("chosen", chosen), ("explicit", explicit)] {
        let system = system_of(request);
        assert!(system.contains(GPT_MARK), "{name}: {system}");
        assert!(!system.contains(GENERIC_MARK), "{name}");
        assert_eq!(request["model"], GPT_MODEL, "{name}");
    }
    let on_fixture = system_of(fixture);
    assert!(on_fixture.contains(GENERIC_MARK));
    assert!(!on_fixture.contains(GPT_MARK));
    assert_eq!(fixture["model"], cache::MODEL);
    for request in [follow_up, last] {
        assert_eq!(system_of(request), system_of(chosen));
        assert_eq!(request["model"], GPT_MODEL);
    }

    let first_run = [chosen.clone(), follow_up.clone(), last.clone()];
    cache::assert_frozen(&setup.provider, &first_run);
    assert!(
        first_run
            .iter()
            .all(|request| output_tokens(request) == Some(SMALL_OUTPUT))
    );
    assert!(
        first_run
            .iter()
            .all(|request| tool_names(request) == tool_names(chosen))
    );
    let completions = setup.completions(5).await;
    let run_id = run.to_string();
    let of_run: Vec<_> = completions
        .into_iter()
        .filter(|event| {
            matches!(&event.kind, event_bus::EventKind::Provider(
                event_bus::ProviderEvent::RequestCompleted { run_id: Some(id), .. }) if id == &run_id)
        })
        .collect();
    cache::assert_usage_reuse(&of_run, 3);
    assert_eq!(setup.capacity.in_use("fixture"), 0);
    setup.provider.assert_drained();
    setup.finish(run).await;
}
