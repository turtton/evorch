//! Settings and authentication changes made through the production core are
//! bookkeeping for later runs: they never rewrite what a running conversation
//! already sent to the provider. The provider is the production wire (routing,
//! HTTP, and the subscription protocol too) with the shared input-derived cache
//! fixture, and the prefix assertions read the recorded requests.
//!
//! Two scenarios. The baseline is a two-turn run on the production wire with the
//! production reload hook (`reload_models`) called between the turns; the test
//! seam supplies a fixed model there, so that hook replaces nothing and the
//! baseline is not a proof about a recomposed model. The second scenario goes
//! through the settings commands and observes the replacement: a project's
//! provider is saved to another endpoint and the models are reloaded between two
//! turns of one conversation. The next request must arrive at the new endpoint,
//! and it must still extend what the first endpoint received.
#[path = "core_settings_cache/project_profile.rs"]
mod project_profile;

use std::sync::Arc;

use async_trait::async_trait;
use event_bus::AgentRunPhase;
use mock_openai::ScriptedResponse;
use sandbox::CredentialStore as _;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_host::provenance::local_desktop;
use workbench_protocol::commands::{Command, ComposerRole, SendChat};
use workbench_protocol::events::{Subscribe, SubscriptionScope, UiEvent};
use workbench_protocol::ids::{OperationId, ProjectId, SessionId, SubmissionId, ThreadId};
use workbench_protocol::namespaces::ProjectionEvent;
use workbench_protocol::namespaces::settings::{
    CredentialRef, ModelInput, OpenaiCompatibleKind, ProviderInput, ReloadModels, SaveProvider,
    SettingsCommand, SettingsEvent, SettingsQuery, SettingsReply,
};
use workbench_protocol::operation::OperationState;
use workbench_protocol::queries::{Query, QueryReply};
use workspace_state::{
    ProjectId as StateProject, SidebarDocument, SidebarStore, ThreadId as StateThread, ThreadRecord,
};

#[allow(dead_code)]
#[path = "../../runtime/tests/mcp_cache_support/mod.rs"]
mod cache;

struct Unisolated;
impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

#[path = "core_settings_cache/provider_capacity.rs"]
mod provider_capacity;
#[path = "core_settings_cache/quota_hold.rs"]
mod quota_hold;
#[path = "core_settings_cache/run_js.rs"]
mod run_js;
#[path = "core_settings_cache/slot_mode.rs"]
mod slot_mode;

#[tokio::test(flavor = "multi_thread")]
async fn two_turns_around_the_reload_hook_keep_the_sent_prefix_on_the_production_wire() {
    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let config = cache::configuration(&provider);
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
    let mut provider_events = provider_bus.subscribe();
    let model = workbench_host::bootstrap::models::compose_production_model(
        &config,
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus.clone(),
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
    )
    .unwrap();
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model,
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut h = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };
    provider.enqueue(vec![cache::answer()]);
    let run: runtime::RunId = {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            // The production Claude transport requires a UUID prompt identity.
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000009").unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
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
    };
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    // The hook a settings save ends with, the one the Evaluator's reload tool
    // uses. The test seam's fixed model is not replaced, so this only shows that
    // calling it between two turns leaves the sent prefix alone.
    (core
        .evaluator
        .reload
        .get()
        .expect("the models are composed"))()
    .unwrap();

    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue after the reload".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    cache::assert_frozen(&provider, &requests);
    let mut completions = Vec::new();
    while completions.len() < 2 {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    cache::assert_usage_reuse(&completions, 2);
    provider.assert_drained();
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}

struct Idle;
#[async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "settings-cache-startup".into()
    }
}

const KEY_VARIABLE: &str = "SETTINGS_CACHE_KEY";

fn provider_input(base_url: &str) -> ProviderInput {
    ProviderInput::OpenaiCompatible {
        name: "fixture".into(),
        kind: OpenaiCompatibleKind::OpenaiCompatible,
        base_url: base_url.into(),
        credential: CredentialRef::Env {
            var: KEY_VARIABLE.into(),
        },
        models: vec![ModelInput {
            id: cache::MODEL.into(),
            enabled: true,
            kind: None,
            context_override: None,
        }],
        excluded_models: vec![],
        default_model: cache::MODEL.into(),
        show_quota: None,
        max_concurrent_requests: None,
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        supports_fast: false,
    }
}

/// Runs one settings command through the production command path and waits for
/// its authoritative result without keeping a subscription across model turns.
async fn settle(
    core: &BootstrappedHost,
    id: &OperationId,
    command: SettingsCommand,
) -> OperationState {
    let projection = core.host.lock().unwrap().projection().clone();
    let subscribe = || {
        projection
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap()
    };
    let mut events = subscribe();
    core.host
        .lock()
        .unwrap()
        .handle_command(Command::Settings(command), local_desktop())
        .unwrap();
    loop {
        let envelope = events.recv().await.expect("settings subscription ended");
        match envelope.event {
            UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation })
                if &operation.operation.operation_id == id =>
            {
                return operation.operation.state;
            }
            UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                eprintln!("settings subscription ended with ResyncRequired: {reason:?}");
                // Register before reading: if the operation is still pending,
                // the new subscription must see its completion.
                events = subscribe();
                let reply = core
                    .host
                    .lock()
                    .unwrap()
                    .handle_query(
                        &SessionId::new("settings-cache").unwrap(),
                        &Query::Settings(SettingsQuery::GetSettingsOperation {
                            operation_id: id.clone(),
                        }),
                        &local_desktop(),
                    )
                    .unwrap();
                let QueryReply::Settings(SettingsReply::Operation(operation)) = reply else {
                    panic!("expected settings operation {id}, got {reply:?}");
                };
                if operation.operation.state.is_final() {
                    return operation.operation.state;
                }
            }
            other => assert!(
                !other.ends_subscription(),
                "settings subscription ended: {other:?}"
            ),
        }
    }
}

/// A project other than the one the core started with composes its own model
/// from the saved files (`SwitchableModel`), which is what a settings save
/// replaces. The core is opened with the production composition of that part;
/// only the startup project's model and the sandbox are test seams.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn saved_provider_replaces_the_model_and_the_next_request_still_extends_the_sent_prefix() {
    // The production model reads its key from the process environment; the
    // name is private to this test file, and nothing else reads it.
    unsafe { std::env::set_var(KEY_VARIABLE, "fixture-key") };
    let project = cache::Project::new();
    let first = cache::Provider::new().await;
    let second = cache::Provider::new().await;
    let first_url = first.profile().base_url;
    let second_url = second.profile().base_url;
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let other = root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let other = other.canonicalize().unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            "version = {}\n\
             [providers.fixture]\n\
             type = 'openai-compatible'\n\
             base_url = '{first_url}'\n\
             api_key_env = '{KEY_VARIABLE}'\n\
             models = ['{model}']\n\
             default_model = '{model}'\n\
             [routing.routes]\n\
             worker = [{{ profile = 'fixture' }}]\n",
            config::CURRENT_VERSION,
            model = cache::MODEL,
        ),
    )
    .unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "startup", &root)
        .unwrap();
    document
        .sidebar
        .add_project(StateProject::new("q"), "other", &other)
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        StateThread::new("t1"),
        StateProject::new("q"),
        "first",
    ));
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model: Arc::new(Idle),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut h = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };
    let mut provider_events = core.runtime.event_bus().subscribe();

    first.enqueue(vec![cache::answer()]);
    let run: runtime::RunId = {
        let send = SendChat {
            project: ProjectId::new("q").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000009").unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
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
    };
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert_eq!(
        first.requests().len(),
        1,
        "the first turn reached the first endpoint"
    );
    assert!(second.requests().is_empty());

    // Save the provider with the other endpoint through the settings commands.
    let revision = match core
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("settings-cache").unwrap(),
            &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Settings(SettingsReply::Settings(snapshot)) => snapshot.revision,
        other => panic!("{other:?}"),
    };
    let save = OperationId::new("save-provider").unwrap();
    assert_eq!(
        settle(
            &core,
            &save,
            SettingsCommand::SaveProvider(Box::new(SaveProvider {
                sign_in: None,
                api_key: None,
                operation_id: save.clone(),
                expected_revision: revision,
                original_name: Some("fixture".into()),
                provider: provider_input(&second_url),
                management_key: None,
            })),
        )
        .await,
        OperationState::Ready
    );
    let saved = std::fs::read_to_string(user.join("config.toml")).unwrap();
    assert!(saved.contains(&second_url), "{saved}");
    // The save applied itself: no reload (a Try again) is needed before the next turn.
    let pending = match core
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("settings-cache").unwrap(),
            &Query::Settings(SettingsQuery::GetSettingsSnapshot {}),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Settings(SettingsReply::Settings(snapshot)) => snapshot.pending_apply(),
        other => panic!("{other:?}"),
    };
    assert!(!pending, "the save applies the provider itself");

    // The next two turns of the same run go to the replacement.
    second.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue after the settings change".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    second.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue once more".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    let before = first.requests();
    let after = second.requests();
    assert_eq!(
        before.len(),
        1,
        "the replaced endpoint received nothing more"
    );
    assert_eq!(after.len(), 2, "the replacement served the later turns");
    // What the first endpoint received is the prefix of what the replacement
    // received, and the tools, their order and descriptions did not move.
    let sequence = [before[0].clone(), after[0].clone(), after[1].clone()];
    cache::assert_frozen(&first, &sequence);
    // The cache of the replacement starts cold and is reused on its next turn.
    let mut completions = Vec::new();
    while completions.len() < 3 {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    cache::assert_usage_reuse(&completions[1..], 2);
    first.assert_drained();
    second.assert_drained();
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}

/// Saving the Features through the production settings command applies the web tools and
/// the PR view to the running core at once, and still leaves what an existing run already
/// sent alone: the next request extends the first (history, tool definitions and their order,
/// cache affinity) and its cache is reused.
#[tokio::test(flavor = "multi_thread")]
async fn saving_the_features_leaves_the_sent_prefix_of_a_running_conversation_alone() {
    use workbench_protocol::namespaces::settings::{
        FeatureSection, FeatureSettingsPatch, FeatureSettingsView, SaveFeatureSettings,
    };

    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let config = cache::configuration(&provider);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!("version = {}\n", config::CURRENT_VERSION),
    )
    .unwrap();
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
    let mut provider_events = provider_bus.subscribe();
    let model = workbench_host::bootstrap::models::compose_production_model(
        &config,
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus.clone(),
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
    )
    .unwrap();
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model,
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut h = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };

    provider.enqueue(vec![cache::answer()]);
    let run: runtime::RunId = {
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
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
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
    };
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert_eq!(provider.requests().len(), 1);

    let features = |core: &BootstrappedHost| -> FeatureSettingsView {
        match core
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("features-cache").unwrap(),
                &Query::Settings(SettingsQuery::GetFeatureSettings {}),
                &local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::FeatureSettings(view)) => *view,
            other => panic!("{other:?}"),
        }
    };
    let before = features(&core);
    assert!(before.restart_pending.is_empty());
    let web_tools_before = core.runtime.web_tools_enabled();

    // Save every section through the production command, while the run is alive.
    let mut pull_requests = before.saved.pull_requests;
    pull_requests.enabled = !pull_requests.enabled;
    let mut browser = before.saved.browser.clone();
    browser.enabled = !browser.enabled;
    let mut cleanup = before.saved.thread_cleanup;
    cleanup.auto_archive_after_days += 30;
    let save = OperationId::new("save-features").unwrap();
    assert_eq!(
        settle(
            &core,
            &save,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id: save.clone(),
                expected_revision: before.revision.clone(),
                changes: FeatureSettingsPatch {
                    pull_requests: Some(pull_requests),
                    agent_web_tools: Some(!web_tools_before),
                    browser: Some(browser),
                    thread_cleanup: Some(cleanup),
                    ..Default::default()
                },
            }),
        )
        .await,
        OperationState::Ready
    );
    // The web tools and the PR view followed at once; the browser and the cleanup wait.
    assert_eq!(core.runtime.web_tools_enabled(), !web_tools_before);
    let after = features(&core);
    assert_eq!(after.running.agent_web_tools, !web_tools_before);
    assert_eq!(
        after.running.pull_requests.enabled, pull_requests.enabled,
        "the PR view is applied to the running service"
    );
    assert_eq!(
        after.restart_pending,
        vec![FeatureSection::Browser, FeatureSection::ThreadCleanup]
    );

    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue after the features were saved".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue once more".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    // History, tool definitions and their order, and the affinity key are those of the first
    // request, and each request extends the one before.
    for request in &requests[1..] {
        assert_eq!(
            request["tools"], requests[0]["tools"],
            "the tool definitions a started run sent did not move after the save"
        );
    }
    cache::assert_frozen(&provider, &requests);
    let mut completions = Vec::new();
    while completions.len() < 3 {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    cache::assert_usage_reuse(&completions, 3);
    provider.assert_drained();
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "a configured core builds a bubblewrap sandbox, which needs Linux"
)]
async fn saving_a_route_and_a_role_leaves_the_sent_prefix_of_a_running_conversation_alone() {
    use workbench_protocol::namespaces::settings::{
        BindingSettingsView, BindingValue, ChainEntry, RouteCandidate, RouteEdit, SaveRoleBinding,
        SaveRouting,
    };

    // The wire is the Responses one: Chat Completions sends no cache key, and this scenario
    // must show the affinity key (the run's id) and a ToolResult both survive the saves.
    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let cache::Provider::Api(mock) = &provider;
    let mut config = cache::configuration(&provider);
    {
        let profile = config.providers.get_mut("fixture").unwrap();
        profile.provider_type = config::ProviderTypeConfig::OpenAi;
        profile.api_protocol = config::ApiProtocolConfig::OpenAiResponses;
    }
    let root = project.root().canonicalize().unwrap();
    let evidence = root.join("evidence.txt");
    std::fs::write(&evidence, "evidence read before the saves\n").unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            "version = {}\n# kept\n[providers.local]\ntype = 'openai-compatible'\nbase_url = 'https://llm.example.invalid/v1'\napi_key_env = 'EVORCH_TEST_ABSENT_KEY'\nmodels = ['m']\ndefault_model = 'm'\n\n[routing.routes]\nfast = [{{ profile = 'local' }}]\n\n[agents.explorer]\nmodels = [{{ route = 'fast' }}]\n",
            config::CURRENT_VERSION
        ),
    )
    .unwrap();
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
    let mut provider_events = provider_bus.subscribe();
    let model = workbench_host::bootstrap::models::compose_production_model(
        &config,
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus.clone(),
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
    )
    .unwrap();
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model,
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut h = cache::Harness {
        runtime: core.runtime.clone(),
        receiver: core.runtime.event_bus().subscribe(),
    };

    // A harmless tool runs first, so the conversation holds a ToolResult before anything is saved.
    let answer = |id: &str| {
        ScriptedResponse::text_stream(
            id,
            cache::MODEL,
            ["Retained analysis with evidence. ".repeat(150)],
        )
    };
    mock.enqueue([
        ScriptedResponse::tool_call(
            "read-evidence",
            cache::MODEL,
            0,
            "call-read-evidence",
            "read",
            [serde_json::json!({ "path": evidence }).to_string()],
        ),
        answer("first"),
    ]);
    let run: runtime::RunId = {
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
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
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
    };
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    let responses = || -> Vec<serde_json::Value> {
        mock.recorded_requests()
            .into_iter()
            .filter(|request| request.path == "/v1/responses")
            .map(|request| request.body)
            .collect()
    };
    let sent = responses();
    assert_eq!(
        sent.len(),
        2,
        "the tool call and the answer after its result"
    );
    assert!(
        sent[1]["input"].as_array().unwrap().iter().any(|item| {
            item["type"] == "function_call_output" && item["call_id"] == "call-read-evidence"
        }),
        "the ToolResult is on the wire before the saves: {}",
        sent[1]["input"]
    );

    // Change only the running review settings. This must not replace the
    // provider prefix or change affinity; the same wire checks below cover this
    // continuation and every following turn, independently of mock cache usage.
    core.runtime
        .set_sandbox_escalation(config::EscalationApproval::User, true);
    mock.enqueue([answer("after-audit-setting")]);
    core.runtime
        .send_message(run, "Continue after the audit setting changed".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    assert_eq!(responses().len(), 3);

    let query = |core: &BootstrappedHost, query: SettingsQuery| -> SettingsReply {
        match core
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("bindings-cache").unwrap(),
                &Query::Settings(query),
                &local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(reply) => reply,
            other => panic!("{other:?}"),
        }
    };
    let bindings = |core: &BootstrappedHost| -> BindingSettingsView {
        match query(core, SettingsQuery::GetBindingSettings { profile: None }) {
            SettingsReply::BindingSettings(view) => *view,
            other => panic!("{other:?}"),
        }
    };
    let snapshot =
        |core: &BootstrappedHost| match query(core, SettingsQuery::GetSettingsSnapshot {}) {
            SettingsReply::Settings(snapshot) => *snapshot,
            other => panic!("{other:?}"),
        };
    let before = bindings(&core);
    let applied = snapshot(&core).applied_revision;
    assert!(applied.is_some());

    // Save a route and then a role through the typed commands, while the run is alive.
    let route = OperationId::new("save-route").unwrap();
    assert_eq!(
        settle(
            &core,
            &route,
            SettingsCommand::SaveRouting(SaveRouting {
                operation_id: route.clone(),
                expected_revision: before.revision.clone(),
                profile: "default".into(),
                edits: vec![RouteEdit {
                    original_name: Some("fast".into()),
                    name: "faster".into(),
                    candidates: vec![RouteCandidate {
                        provider_profile: "local".into(),
                        model: Some("m".into()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }],
                }],
            }),
        )
        .await,
        OperationState::Ready
    );
    let renamed = bindings(&core);
    assert_ne!(renamed.revision, before.revision);
    assert!(renamed.routes.iter().any(|route| route.name == "faster"));
    let role = OperationId::new("save-role").unwrap();
    assert_eq!(
        settle(
            &core,
            &role,
            SettingsCommand::SaveRoleBinding(Box::new(SaveRoleBinding {
                operation_id: role.clone(),
                expected_revision: renamed.revision.clone(),
                profile: "default".into(),
                role: "explorer".into(),
                binding: BindingValue {
                    models: vec![ChainEntry {
                        preset: None,
                        route: "faster".into(),
                        reasoning_effort: None,
                        when_unavailable: Default::default(),
                    }],
                    ..BindingValue::default()
                },
                categories: vec![],
            })),
        )
        .await,
        OperationState::Ready
    );
    // Saved and applied by the saves themselves: the running core holds what the last one wrote.
    let after = snapshot(&core);
    assert_ne!(after.applied_revision, applied);
    assert_eq!(after.applied_revision, Some(after.revision.clone()));
    assert!(!after.pending_apply(), "the saves apply themselves");

    mock.enqueue([answer("after-saves")]);
    core.runtime
        .send_message(
            run,
            "Continue after the route and the role were saved".into(),
        )
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;
    mock.enqueue([answer("once-more")]);
    core.runtime
        .send_message(run, "Continue once more".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    // An explicit reload applies the saves; the conversation keeps its model, so the turn after
    // it still extends what was sent.
    let reload = OperationId::new("reload-after-typed-saves").unwrap();
    assert_eq!(
        settle(
            &core,
            &reload,
            SettingsCommand::ReloadModels(ReloadModels {
                operation_id: reload.clone(),
            }),
        )
        .await,
        OperationState::Ready
    );
    assert!(!snapshot(&core).pending_apply());
    mock.enqueue([answer("after-reload")]);
    core.runtime
        .send_message(run, "Continue after the reload".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    let requests = responses();
    assert_eq!(requests.len(), 6);
    // Tool definitions and their order, and the history, stay as sent: each request extends the
    // one before.
    for pair in requests.windows(2) {
        assert_eq!(
            pair[0]["tools"], pair[1]["tools"],
            "the tool definitions a started run sent did not move after the save"
        );
        mock_openai::cache_contract::assert_append_only(
            mock_openai::cache_contract::CacheProtocol::Codex,
            &pair[0],
            &pair[1],
        )
        .unwrap();
    }
    // The ToolResult sent before the saves is carried unchanged through the saves and the reload.
    let result_of = |request: &serde_json::Value| {
        request["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .cloned()
    };
    let result = result_of(&requests[1]).expect("the ToolResult");
    for request in &requests[2..] {
        assert_eq!(result_of(request).as_ref(), Some(&result));
    }
    // The affinity key is sent, is not empty, and is the same on every request: the saves and the
    // reload did not move it.
    let key = requests[0]["prompt_cache_key"]
        .as_str()
        .expect("the Responses wire sends the affinity key");
    assert!(!key.is_empty());
    assert_eq!(key, run.to_string());
    for request in &requests {
        assert_eq!(request["prompt_cache_key"], key);
        assert_eq!(request["model"], requests[0]["model"]);
        assert_eq!(request["instructions"], requests[0]["instructions"]);
    }
    let mut completions = Vec::new();
    while completions.len() < 6 {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    cache::assert_usage_reuse(&completions, 6);
    assert_eq!(mock.remaining_scripts(), 0);
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}

/// A shield-only save changes the next escalation in another live conversation, not a
/// single byte of that conversation's sent provider input.
#[tokio::test(flavor = "multi_thread")]
async fn saving_escalation_changes_a_live_thread_without_resetting_its_provider_cache() {
    use config::EscalationApproval;
    use workbench_protocol::namespaces::settings::{
        FeatureSettingsPatch, FeatureSettingsView, SandboxEscalationMode, SandboxEscalationPatch,
        SaveFeatureSettings,
    };

    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            "version = {}\n[sandbox]\nescalation_approval = 'user'\n",
            config::CURRENT_VERSION
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("evidence.txt"),
        "retained escalation cache evidence",
    )
    .unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
    // Escalation exists only in an approved project.
    document.sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    for thread in ["t1", "t2"] {
        document.sidebar.threads.push(ThreadRecord::new(
            StateThread::new(thread),
            StateProject::new("p"),
            thread,
        ));
    }
    document.sidebar.refresh_derived();
    store.write(&store.lock().unwrap(), &document).unwrap();

    let provider_bus = Arc::new(event_bus::EventBus::new(4096));
    let mut provider_events = provider_bus.subscribe();
    let model = workbench_host::bootstrap::models::compose_production_model(
        &cache::configuration(&provider),
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus.clone(),
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
    )
    .unwrap();
    let open = || {
        BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: user.clone(),
                project_root: root.clone(),
                ownership_root: project.sockets().to_path_buf(),
            },
            TestSeams {
                model: model.clone(),
                sandbox: Arc::new(Unisolated),
            },
        )
    };
    let mut core = open().await.unwrap();
    let mut events = core.runtime.event_bus().subscribe();
    let send = |core: &BootstrappedHost, thread: &str, submission_id: &str| -> runtime::RunId {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            submission_id: SubmissionId::new(submission_id).unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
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
    };
    let settings = |core: &BootstrappedHost| -> FeatureSettingsView {
        match core
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("escalation-cache").unwrap(),
                &Query::Settings(SettingsQuery::GetFeatureSettings {}),
                &local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::FeatureSettings(view)) => *view,
            other => panic!("{other:?}"),
        }
    };

    // The settings surface isn't tied to the first thread (or to any conversation).
    provider.enqueue(vec![cache::answer()]);
    let first = send(&core, "t1", "00000000-0000-4000-8000-000000000010");
    cache::through(&mut events, first, AgentRunPhase::Waiting).await;
    provider.enqueue(vec![
        cache::call_with(
            &provider.tool_name("read"),
            serde_json::json!({"file_path": "evidence.txt"}),
        ),
        cache::answer(),
    ]);
    let other = send(&core, "t2", "00000000-0000-4000-8000-000000000011");
    cache::through(&mut events, other, AgentRunPhase::Waiting).await;
    let before = provider.requests();
    assert_eq!(before.len(), 3);
    assert!(
        before[2]["messages"]
            .to_string()
            .contains("retained escalation cache evidence"),
        "the already sent prefix includes a ToolResult"
    );
    let view = settings(&core);
    assert_eq!(
        view.running.sandbox_escalation.mode,
        SandboxEscalationMode::User
    );

    let id = OperationId::new("shield-save").unwrap();
    assert_eq!(
        settle(
            &core,
            &id,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id: id.clone(),
                expected_revision: view.revision,
                changes: FeatureSettingsPatch {
                    sandbox_escalation: Some(SandboxEscalationPatch {
                        mode: Some(SandboxEscalationMode::Off),
                        escalate_to_user_on_deny: None
                    }),
                    ..Default::default()
                },
            })
        )
        .await,
        OperationState::Ready
    );
    assert_eq!(
        settings(&core).running.sandbox_escalation.mode,
        SandboxEscalationMode::Off
    );

    // Under the prior User mode this call would wait for approval. Off instead
    // feeds the denial back without executing the command or asking the operator.
    provider.enqueue(vec![
        cache::call_with(&provider.tool_name("shell"), serde_json::json!({
            "command": "printf shield-cache-canary", "sandbox_access": "unsandboxed", "justification": "exercise the changed review route"
        })),
        cache::answer(),
    ]);
    core.runtime
        .send_message(other, "Continue after the shield save".into())
        .unwrap();
    loop {
        use event_bus::{EventKind, LifecycleEvent, ToolEvent};
        match events.recv().await.unwrap().kind {
            EventKind::Tool(ToolEvent::ApprovalRequested { .. }) => {
                panic!("Off must not request human approval")
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == other.to_string() =>
            {
                match to {
                    AgentRunPhase::Waiting => break,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                        panic!("unexpected terminal state {to:?}")
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(other, "Continue once more".into())
        .unwrap();
    cache::through(&mut events, other, AgentRunPhase::Waiting).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 6);
    assert!(
        requests[4]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("shell escalation is disabled"))
            }),
        "the still-running thread received the denial, not the command's output"
    );
    cache::assert_frozen(&provider, &requests[1..]);
    let mut completions = Vec::new();
    while completions.len() < requests.len() {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    // The first thread can warm the shared initial prefix. Only compare sequential
    // requests from the second run, including the first and second turns after the save.
    let usage = |event: &event_bus::Event| match event.kind {
        event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
            input_tokens,
            cache_read_tokens,
            ..
        }) => (input_tokens, cache_read_tokens),
        _ => unreachable!("filtered to request completions"),
    };
    for pair in completions[1..].windows(2) {
        assert!(
            usage(&pair[1]).1 >= usage(&pair[0]).0,
            "the complete prior request must be reused"
        );
    }
    provider.assert_drained();
    for run in [first, other] {
        core.runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        core.runtime.wait(run).await.unwrap();
    }
    core.shutdown().await.unwrap();
    drop(core); // Release the storage writer lease before the next core opens.
    let mut restarted = open().await.unwrap();
    assert_eq!(
        settings(&restarted).saved.sandbox_escalation.mode,
        SandboxEscalationMode::Off
    );
    assert_eq!(
        restarted
            .runtime
            .execution_policy(runtime::Role::Worker)
            .escalation_approval,
        EscalationApproval::Off
    );
    restarted.shutdown().await.unwrap();
}

/// A person's pin or reset of one thread's review setting, sent as the real command, changes
/// the next escalation of that thread only: the provider input already sent stays
/// byte-identical and the next requests still reuse it.
#[tokio::test(flavor = "multi_thread")]
async fn pinning_a_threads_review_setting_changes_its_next_call_without_resetting_its_provider_cache()
 {
    use config::EscalationApproval;
    use workbench_protocol::commands::ThreadTarget;
    use workbench_protocol::namespaces::settings::{
        SandboxEscalationFeature, SandboxEscalationMode,
    };
    use workbench_protocol::namespaces::workspace::{SetThreadSandboxReview, WorkspaceResult};
    use workbench_protocol::namespaces::{WorkspaceCommand, WorkspaceQuery, WorkspaceReply};

    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            "version = {}\n[sandbox]\nescalation_approval = 'user'\n",
            config::CURRENT_VERSION
        ),
    )
    .unwrap();
    std::fs::write(root.join("evidence.txt"), "retained thread pin evidence").unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
    // Escalation exists only in an approved project.
    document.sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    for thread in ["t1", "t2"] {
        document.sidebar.threads.push(ThreadRecord::new(
            StateThread::new(thread),
            StateProject::new("p"),
            thread,
        ));
    }
    document.sidebar.refresh_derived();
    store.write(&store.lock().unwrap(), &document).unwrap();

    let provider_bus = Arc::new(event_bus::EventBus::new(4096));
    let mut provider_events = provider_bus.subscribe();
    let model = workbench_host::bootstrap::models::compose_production_model(
        &cache::configuration(&provider),
        &workbench_host::bootstrap::models::ProductionModel {
            load_options: config::LoadOptions {
                user_config_dir: Some(user.clone()),
                ..Default::default()
            },
            credential_store: project.secrets.clone(),
            bus: provider_bus.clone(),
            env: Arc::new(routing::MapEnv::from_iter([(
                "MCP_CACHE_KEY",
                "fixture-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
        },
    )
    .unwrap();
    let mut core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: user.clone(),
            project_root: root.clone(),
            ownership_root: project.sockets().to_path_buf(),
        },
        TestSeams {
            model: model.clone(),
            sandbox: Arc::new(Unisolated),
        },
    )
    .await
    .unwrap();
    let mut events = core.runtime.event_bus().subscribe();
    let send = |thread: &str, submission_id: &str| -> runtime::RunId {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            submission_id: SubmissionId::new(submission_id).unwrap(),
            composer_role: ComposerRole::Worker,
            text: cache::GOAL.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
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
    };
    let revision = |thread: &str| match core
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("thread-pin-cache").unwrap(),
            &Query::Workspace(WorkspaceQuery::GetThreadDetail(ThreadTarget {
                thread: ThreadId::new(thread).unwrap(),
            })),
            &local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Workspace(WorkspaceReply::ThreadDetail(detail)) => detail.revision,
        other => panic!("{other:?}"),
    };
    let pin = |thread: &str,
               value: Option<SandboxEscalationFeature>,
               who: workbench_protocol::envelope::Provenance|
     -> WorkspaceResult {
        let expected_revision = revision(thread);
        let reply = core
            .host
            .lock()
            .unwrap()
            .handle_command(
                Command::Workspace(WorkspaceCommand::SetThreadSandboxReview(
                    SetThreadSandboxReview {
                        thread: ThreadId::new(thread).unwrap(),
                        expected_revision,
                        value,
                    },
                )),
                who,
            )
            .unwrap();
        match *reply.result.unwrap() {
            workbench_protocol::commands::CommandResult::Workspace(result) => result,
            other => panic!("{other:?}"),
        }
    };

    provider.enqueue(vec![cache::answer()]);
    let first = send("t1", "00000000-0000-4000-8000-000000000020");
    cache::through(&mut events, first, AgentRunPhase::Waiting).await;
    provider.enqueue(vec![
        cache::call_with(
            &provider.tool_name("read"),
            serde_json::json!({"file_path": "evidence.txt"}),
        ),
        cache::answer(),
    ]);
    let other = send("t2", "00000000-0000-4000-8000-000000000021");
    cache::through(&mut events, other, AgentRunPhase::Waiting).await;
    let before = provider.requests();
    assert_eq!(before.len(), 3);

    // An agent cannot pin; the person can. t2 now escapes the global User setting, t1 does not.
    let agent = workbench_protocol::envelope::Provenance::agent(
        workbench_protocol::ids::RunId::new("run-agent").unwrap(),
    );
    let off = SandboxEscalationFeature {
        mode: SandboxEscalationMode::Off,
        escalate_to_user_on_deny: false,
    };
    assert!(matches!(
        pin("t2", Some(off), agent),
        WorkspaceResult::Rejected(_)
    ));
    assert_eq!(
        core.runtime.effective_sandbox_review(Some("t2")),
        Some((EscalationApproval::User, false))
    );
    assert!(matches!(
        pin("t2", Some(off), local_desktop()),
        WorkspaceResult::Applied(_)
    ));
    assert_eq!(
        core.runtime.effective_sandbox_review(Some("t2")),
        Some((EscalationApproval::Off, false))
    );
    assert_eq!(
        core.runtime.effective_sandbox_review(Some("t1")),
        Some((EscalationApproval::User, false)),
        "another thread keeps following the global setting"
    );

    provider.enqueue(vec![
        cache::call_with(&provider.tool_name("shell"), serde_json::json!({
            "command": "printf pin-cache-canary", "sandbox_access": "unsandboxed", "justification": "exercise the pinned review route"
        })),
        cache::answer(),
    ]);
    core.runtime
        .send_message(other, "Continue after the pin".into())
        .unwrap();
    loop {
        use event_bus::{EventKind, LifecycleEvent, ToolEvent};
        match events.recv().await.unwrap().kind {
            EventKind::Tool(ToolEvent::ApprovalRequested { .. }) => {
                panic!("Off must not request human approval")
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == other.to_string() =>
            {
                match to {
                    AgentRunPhase::Waiting => break,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                        panic!("unexpected terminal state {to:?}")
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // Reset returns the thread to the global setting; the next turn is a plain continuation.
    assert!(matches!(
        pin("t2", None, local_desktop()),
        WorkspaceResult::Applied(_)
    ));
    assert_eq!(
        core.runtime.effective_sandbox_review(Some("t2")),
        Some((EscalationApproval::User, false))
    );
    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(other, "Continue once more".into())
        .unwrap();
    cache::through(&mut events, other, AgentRunPhase::Waiting).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 6);
    assert!(
        requests[4]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("shell escalation is disabled"))
            }),
        "the pinned thread received the denial, not the command's output"
    );
    cache::assert_frozen(&provider, &requests[1..]);
    let mut completions = Vec::new();
    while completions.len() < requests.len() {
        let event = provider_events.recv().await.unwrap();
        if matches!(
            event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. })
        ) {
            completions.push(event);
        }
    }
    let usage = |event: &event_bus::Event| match event.kind {
        event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
            input_tokens,
            cache_read_tokens,
            ..
        }) => (input_tokens, cache_read_tokens),
        _ => unreachable!("filtered to request completions"),
    };
    for pair in completions[1..].windows(2) {
        assert!(
            usage(&pair[1]).1 >= usage(&pair[0]).0,
            "the complete prior request must be reused"
        );
    }
    provider.assert_drained();
    for run in [first, other] {
        core.runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        core.runtime.wait(run).await.unwrap();
    }
    core.shutdown().await.unwrap();
}
