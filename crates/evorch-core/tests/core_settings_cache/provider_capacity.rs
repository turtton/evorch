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
    let project = cache::Project::new();
    let provider = cache::Provider::new(subscription).await;
    let mut config = cache::configuration(&provider);
    shape(&mut config);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        StateThread::new("t1"),
        StateProject::new("p"),
        "first",
    ));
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
    fn start_chat(&self) -> runtime::RunId {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000009").unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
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

// Given: a follow-up of a run that has already sent, while its profile's only slot is held.
// When: the follow-up waits and then goes out when the slot is returned, and a third turn follows.
// Then: nothing was sent while it waited, and every request extends the previous one with the
// same tools, with the whole earlier input cached on the turns after the wait.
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
        setup.provider.enqueue(vec![cache::answer()]);
        let run = setup.start_chat();
        setup.turn_done(run).await;
        assert_eq!(setup.capacity.in_use("fixture"), 0);

        let held = setup
            .capacity
            .try_acquire("fixture")
            .expect("the slot is free");
        setup.provider.enqueue(vec![cache::answer()]);
        setup
            .core
            .runtime
            .send_message(run, "Continue after the wait".into())
            .unwrap();
        setup.waiting(run).await;
        assert_eq!(
            setup.provider.requests().len(),
            1,
            "the follow-up must not be sent while its profile is full"
        );
        drop(held);
        setup.turn_done(run).await;

        setup.provider.enqueue(vec![cache::answer()]);
        setup
            .core
            .runtime
            .send_message(run, "And once more".into())
            .unwrap();
        setup.turn_done(run).await;

        let requests = setup.provider.requests();
        assert_eq!(requests.len(), 3);
        cache::assert_frozen(&setup.provider, &requests);
        let completions = setup.completions(3).await;
        cache::assert_usage_reuse(&completions, 3);
        assert_eq!(setup.capacity.in_use("fixture"), 0);
        setup.provider.assert_drained();
        setup.finish(run).await;
    }
}

// Given: a worker chain [fixture, other] whose first member is full, and `other` with a smaller
// output limit than `fixture`.
// When: a new run starts, and after `fixture` is free again, takes a second turn.
// Then: the very first request is `other`'s (its own settings on the wire), and the next turn
// stays on `other` with the first request as its prefix: the freed slot moves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_run_that_starts_on_the_next_member_keeps_that_members_prefix_after_the_first_frees_up()
 {
    let mut setup = open(false, |config| {
        config
            .providers
            .get_mut("fixture")
            .unwrap()
            .max_concurrent_requests = std::num::NonZeroU32::new(1);
        let mut other = config.providers["fixture"].clone();
        other.max_concurrent_requests = None;
        other.models[0].preset = Some("small".into());
        config.providers.insert("other".into(), other);
        config.model_presets.insert(
            "small".into(),
            config::ModelPresetConfig {
                max_output_tokens: Some(SMALL_OUTPUT),
                ..Default::default()
            },
        );
        config
            .routing
            .routes
            .get_mut("worker")
            .unwrap()
            .push(config::RouteCandidateConfig {
                profile: "other".into(),
                ..Default::default()
            });
    })
    .await;
    let held = setup
        .capacity
        .try_acquire("fixture")
        .expect("the slot is free");

    setup.provider.enqueue(vec![cache::answer()]);
    let run = setup.start_chat();
    setup.turn_done(run).await;
    let first = setup.provider.requests();
    assert_eq!(first.len(), 1);
    assert_eq!(
        output_tokens(&first[0]),
        Some(SMALL_OUTPUT),
        "the first request carries the settings of the member it was sent to"
    );
    assert!(!setup.capacity.is_waiting(&run.to_string()));

    drop(held);
    setup.provider.enqueue(vec![cache::answer()]);
    setup
        .core
        .runtime
        .send_message(run, "Continue after the first member freed up".into())
        .unwrap();
    setup.turn_done(run).await;
    setup.provider.enqueue(vec![cache::answer()]);
    setup
        .core
        .runtime
        .send_message(run, "And once more".into())
        .unwrap();
    setup.turn_done(run).await;

    let requests = setup.provider.requests();
    assert_eq!(requests.len(), 3);
    cache::assert_frozen(&setup.provider, &requests);
    assert!(
        requests
            .iter()
            .all(|request| output_tokens(request) == Some(SMALL_OUTPUT)),
        "every turn stays on the member the run started on"
    );
    let completions = setup.completions(3).await;
    cache::assert_usage_reuse(&completions, 3);
    assert_eq!(setup.capacity.in_use("fixture"), 0);
    setup.provider.assert_drained();
    setup.finish(run).await;
}
