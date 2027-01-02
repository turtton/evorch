//! Trust and sidebar changes made through the production core are bookkeeping
//! for later runs: they never rewrite what a running conversation already sent
//! to the provider. The provider is the production wire (routing, HTTP, and the
//! subscription protocol too) with the shared input-derived cache fixture, and
//! the prefix assertions read the recorded requests, not the model's own view.
use std::sync::Arc;

use event_bus::AgentRunPhase;
use sandbox::CredentialStore;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};
use workbench_host::provenance::local_desktop;
use workbench_protocol::commands::{Command, CommandResult, ComposerRole, SendChat, ThreadTarget};
use workbench_protocol::ids::{ProjectId, SessionId, SubmissionId, ThreadId};
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::namespaces::{WorkspaceQuery, WorkspaceReply};
use workbench_protocol::queries::{PageRequest, Query, QueryReply};
use workspace_state::{
    ProjectId as StateProject, SidebarDocument, SidebarStore, ThreadId as StateThread, ThreadRecord,
};

#[path = "core_workspace_cache/branch.rs"]
mod branch;
#[allow(dead_code)]
#[path = "../../runtime/tests/mcp_cache_support/mod.rs"]
mod cache;
#[path = "../shared-test-support/host_quiesce.rs"]
mod host_quiesce;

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

struct Core<'a>(&'a BootstrappedHost);

impl Core<'_> {
    fn query(&self, query: WorkspaceQuery) -> WorkspaceReply {
        match self
            .0
            .host
            .lock()
            .unwrap()
            .handle_query(
                &SessionId::new("test").unwrap(),
                &Query::Workspace(query),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Workspace(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    fn apply(&self, command: WorkspaceCommand) {
        let reply = self
            .0
            .host
            .lock()
            .unwrap()
            .handle_command(Command::Workspace(command), local_desktop())
            .unwrap();
        match reply.result.map(|result| *result) {
            Some(CommandResult::Workspace(WorkspaceResult::Applied(_))) => (),
            other => panic!("{other:?}"),
        }
    }

    fn access(&self) -> ProjectAccessView {
        match self.query(WorkspaceQuery::GetProjectAccess(ProjectTarget {
            project: ProjectId::new("p").unwrap(),
        })) {
            WorkspaceReply::ProjectAccess(view) => *view,
            other => panic!("{other:?}"),
        }
    }

    fn detail(&self) -> ThreadDetail {
        match self.query(WorkspaceQuery::GetThreadDetail(ThreadTarget {
            thread: ThreadId::new("t1").unwrap(),
        })) {
            WorkspaceReply::ThreadDetail(detail) => *detail,
            other => panic!("{other:?}"),
        }
    }

    fn family(&self) -> FamilyView {
        match self.query(WorkspaceQuery::ListFamilies(PageRequest::default())) {
            WorkspaceReply::Families(page) => page.items.into_iter().next().unwrap(),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn trust_and_sidebar_changes_keep_the_sent_prefix_on_the_production_wire() {
    wire_workflow(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_prepare_cancel_keeps_the_sent_prefix_on_the_production_wire() {
    wire_workflow(true).await;
}

async fn wire_workflow(restart: bool) {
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
    let thread = core
        .runtime
        .with_storage_reader(|db| db.thread("t1"))
        .unwrap()
        .flatten()
        .unwrap();
    assert_eq!(
        thread.root_run_id.as_deref(),
        Some(run.to_string().as_str())
    );
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    if restart {
        let gate = core.host.lock().unwrap().service().restart_gate();
        let quiesce =
            host_quiesce::HostQuiesce::begin(&core.runtime, &gate, core.restart_producers(), 1)
                .unwrap();
        quiesce.sealing().await.unwrap();
        let proof = quiesce.seal().await.unwrap();
        proof.validate(&core.runtime).unwrap();
        assert!(gate.busy());
        assert!(core.busy());
        assert_eq!(provider.requests().len(), 1);
        let refused = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t1").unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000010").unwrap(),
            composer_role: ComposerRole::Worker,
            text: "must never be replayed".into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        assert!(
            core.host
                .lock()
                .unwrap()
                .handle_command(
                    Command::Conversation(
                        workbench_protocol::namespaces::ConversationCommand::SendChat(refused)
                    ),
                    local_desktop()
                )
                .is_err()
        );
        quiesce.cancel().unwrap();
        assert!(proof.validate(&core.runtime).is_err());
        assert!(
            core.runtime
                .list_agents()
                .iter()
                .any(|agent| agent.run_id == run)
        );
    }
    // Everything the workspace area can change, while the run is open.
    let extra = tempfile::tempdir().unwrap();
    let reference = tempfile::tempdir().unwrap();
    let client = Core(&core);
    client.apply(WorkspaceCommand::SetProjectTrust(SetProjectTrust {
        project: ProjectId::new("p").unwrap(),
        trust: TrustLevel::Approved,
        expected_revision: client.access().revision,
    }));
    client.apply(WorkspaceCommand::UpdateAllowedDirectory(
        UpdateAllowedDirectory {
            project: ProjectId::new("p").unwrap(),
            action: AllowedDirectoryAction::Add {
                path: extra.path().to_string_lossy().into_owned(),
                trust: TrustLevel::Approved,
            },
            expected_revision: client.access().revision,
        },
    ));
    client.apply(WorkspaceCommand::RenameThread(RenameThread {
        thread: ThreadId::new("t1").unwrap(),
        title: "renamed".into(),
        expected_revision: client.detail().revision,
    }));
    client.apply(WorkspaceCommand::SetThreadExtraReadDirs(
        SetThreadExtraReadDirs {
            thread: ThreadId::new("t1").unwrap(),
            dirs: vec![reference.path().to_string_lossy().into_owned()],
            expected_revision: client.detail().revision,
        },
    ));
    let family = client.family();
    let identity = FamilyIdentity {
        key: family.key.clone(),
        membership_epoch: family.membership_epoch,
    };
    client.apply(WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
        thread: ThreadId::new("t1").unwrap(),
        pinned: true,
        expected_family: identity.clone(),
        expected_revision: family.pin_revision,
    }));
    let family = client.family();
    client.apply(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
        thread: ThreadId::new("t1").unwrap(),
        archived: true,
        expected_family: identity,
        expected_revision: family.archive_revision,
    }));

    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue after the workspace changes".into())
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

/// A message typed into a lane's thread, which the host never bound and the sidebar never listed,
/// continues the lane's own root: that root's requests stay append-only on the production wire
/// (model, settings, tools, history), reuse the provider's input-derived cache on the turn after
/// it, and no other run asks the provider anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_an_unbound_lane_keeps_the_lane_roots_sent_prefix_on_the_production_wire() {
    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let mut config = cache::configuration(&provider);
    let route = config.routing.routes["worker"].clone();
    config.routing.routes.insert("orchestrator".into(), route);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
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
    let send = |thread: &str, submission: &str, role: ComposerRole, text: &str| {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            // The production Claude transport requires a UUID prompt identity.
            submission_id: SubmissionId::new(submission).unwrap(),
            composer_role: role,
            text: text.into(),
            skills: vec![],
            attachments: vec![],
            model_preference: None,
            fork_seed: None,
            thread_review: None,
        };
        let mut host = core.host.lock().unwrap();
        host.reserve_new_chat_thread(&send).unwrap();
        let run: runtime::RunId = host
            .handle_command(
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
            .unwrap();
        run
    };

    provider.enqueue(vec![cache::answer()]);
    let lead = send(
        "lead",
        "00000000-0000-4000-8000-000000000021",
        ComposerRole::Orchestrator,
        cache::GOAL,
    );
    cache::through(&mut h.receiver, lead, AgentRunPhase::Waiting).await;
    provider.enqueue(vec![cache::answer()]);
    let lane = core
        .runtime
        .open_lane(
            lead,
            "cache-lane",
            serde_json::from_value(serde_json::json!({
                "objective": "Keep the sent prefix", "inputs": [], "deliverables": ["patch"],
                "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
                "report_policy": "attached"
            }))
            .unwrap(),
        )
        .unwrap();
    cache::through(&mut h.receiver, lane.root_run_id, AgentRunPhase::Waiting).await;
    branch::assert_lane_cannot_be_branch_source(&core, lane.root_run_id, &lane.thread_id);

    // The lane's input is also an intervention notice to its lead, which wakes the lead for
    // a request of its own: scripts are queued for it too, and only the lane's turns are
    // awaited.
    provider.enqueue(vec![cache::answer(), cache::answer()]);
    let accepted = send(
        &lane.thread_id,
        "00000000-0000-4000-8000-000000000022",
        ComposerRole::Worker,
        "an individual message to the lane",
    );
    assert_eq!(accepted, lane.root_run_id);
    let request_runs = [lead.to_string(), lane.root_run_id.to_string()];
    let mut running = [false; 2];
    let mut waiting = [false; 2];
    while !waiting.into_iter().all(|reached| reached) {
        let event = h.receiver.recv().await.unwrap();
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            ..
        }) = &event.kind
            && let Some(index) = request_runs.iter().position(|expected| expected == run_id)
        {
            match *to {
                AgentRunPhase::Running => running[index] = true,
                AgentRunPhase::Waiting if running[index] => waiting[index] = true,
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                    panic!("run {run_id} ended before returning to Waiting: {event:?}");
                }
                _ => {}
            }
        }
    }
    provider.enqueue(vec![cache::answer(), cache::answer()]);
    core.runtime
        .send_message(lane.root_run_id, "and a next turn".into())
        .unwrap();
    cache::through(&mut h.receiver, lane.root_run_id, AgentRunPhase::Waiting).await;
    let all_requests = provider.requests();
    let total_requests = all_requests.len();
    let lane_requests: Vec<_> = all_requests
        .into_iter()
        .filter(|request| {
            request["messages"]
                .to_string()
                .contains("Agent-authored lane brief from")
        })
        .collect();
    assert_eq!(lane_requests.len(), 3);
    cache::assert_frozen(&provider, &lane_requests);

    // Count all completions, regardless of run ID. A bad affinity must reach the assertion below,
    // not stall the test's event-drain condition.
    let mut completions = Vec::new();
    while completions.len() < total_requests {
        let event = provider_events.recv().await.unwrap();
        match event.kind {
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                run_id,
                input_tokens,
                cache_read_tokens,
                ..
            }) => completions.push((run_id, input_tokens, cache_read_tokens)),
            event_bus::EventKind::Diagnostic(d) => {
                assert_ne!(d.code, "CacheRegression", "{d:?}");
            }
            _ => {}
        }
    }

    assert_eq!(
        completions.len(),
        total_requests,
        "every recorded provider request must have one RequestCompleted event"
    );
    assert_ne!(
        lane_requests[0]["messages"].as_array().map(Vec::len),
        lane_requests[2]["messages"].as_array().map(Vec::len),
        "the later request carries the appended input"
    );
    let lane_usage: Vec<_> = completions
        .iter()
        .filter(|(run, ..)| run.as_deref() == Some(request_runs[1].as_str()))
        .collect();
    assert_eq!(
        lane_usage.len(),
        lane_requests.len(),
        "each request with the lane brief must complete under the lane root run ID"
    );
    for pair in lane_usage.windows(2) {
        assert!(
            pair[1].2 >= pair[0].1,
            "the lane root's whole prior input must be cached: {pair:?}"
        );
    }
    for run in [lane.root_run_id, lead] {
        core.runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        core.runtime.wait(run).await.unwrap();
    }
    core.shutdown().await.unwrap();
}

/// Reads provider events until `run` has `total` finished requests among `completions`
/// (`(run, input tokens, cache read tokens)` of every request seen); a cache regression
/// diagnostic fails the test.
async fn completed(
    events: &mut event_bus::EventReceiver,
    completions: &mut Vec<(Option<String>, u64, u64)>,
    run: &str,
    total: usize,
) {
    while completions
        .iter()
        .filter(|(id, ..)| id.as_deref() == Some(run))
        .count()
        < total
    {
        let event = events.recv().await.unwrap();
        match &event.kind {
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                run_id,
                input_tokens,
                cache_read_tokens,
                ..
            }) => completions.push((run_id.clone(), *input_tokens, *cache_read_tokens)),
            event_bus::EventKind::Diagnostic(d) => {
                assert_ne!(d.code, "CacheRegression", "{d:?}");
            }
            _ => (),
        }
    }
}

/// Defines the `quick` category of the Worker role, served by `model` of the fixture provider.
fn add_quick(config: &mut config::Config, model: &str) {
    config
        .providers
        .get_mut("fixture")
        .unwrap()
        .models
        .push(config::ModelEntryConfig::enabled(model));
    config.routing.routes.insert(
        "quick".into(),
        vec![config::RouteCandidateConfig {
            profile: "fixture".into(),
            model: Some(model.into()),
            ..Default::default()
        }],
    );
    config.agents.worker.categories.insert(
        "quick".into(),
        config::types::agents::CategoryBindingConfig {
            models: vec![config::types::agents::ChainEntryConfig::route("quick")],
            ..Default::default()
        }
        .into(),
    );
}

/// A new conversation whose applied model defines `quick`: the title is asked of the quick
/// model in a request of its own, so the conversation's requests stay append-only with the same
/// model, settings, tools and cache affinity, and the turn after the title reuses the provider's
/// input-derived cache. Everything is read from the requests the provider recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_quick_title_request_leaves_the_conversation_prefix_and_affinity_intact_on_the_production_wire()
 {
    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let quick_model = "mock-quick";
    let mut config = cache::configuration(&provider);
    add_quick(&mut config, quick_model);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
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
    let title_work = core.area_work_notify();

    // One answer for the conversation turn and one for the title request, whichever the
    // provider is asked first.
    provider.enqueue(vec![cache::answer(), cache::answer()]);
    let run: runtime::RunId = {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("fresh").unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000011").unwrap(),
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
    title_work.notified().await;
    assert!(
        store
            .read_unlocked()
            .unwrap()
            .sidebar
            .threads
            .iter()
            .any(|t| t.id.to_string() == "fresh" && !t.title_is_placeholder),
        "the title request was answered and the placeholder settled"
    );

    provider.enqueue(vec![cache::answer()]);
    core.runtime
        .send_message(run, "Continue after the title".into())
        .unwrap();
    cache::through(&mut h.receiver, run, AgentRunPhase::Waiting).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let (titles, conversation): (Vec<_>, Vec<_>) = requests
        .iter()
        .partition(|request| request.to_string().contains("concise thread title"));
    assert_eq!(titles.len(), 1, "{titles:?}");
    assert_eq!(titles[0]["model"], quick_model);
    assert!(
        titles[0]
            .get("tools")
            .and_then(|tools| tools.as_array())
            .is_none_or(Vec::is_empty),
        "the title request offers no tools"
    );
    assert_eq!(conversation.len(), 2);
    for request in &conversation {
        assert_eq!(request["model"], provider.model());
        assert!(!request.to_string().contains(quick_model));
    }
    let conversation: Vec<_> = conversation.into_iter().cloned().collect();
    cache::assert_frozen(&provider, &conversation);

    let mut usage = Vec::new();
    let mut titled = false;
    while usage.len() < 2 || !titled {
        let event = provider_events.recv().await.unwrap();
        match &event.kind {
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                run_id,
                input_tokens,
                cache_read_tokens,
                ..
            }) => {
                if run_id.as_deref() == Some(&run.to_string()) {
                    usage.push((*input_tokens, *cache_read_tokens));
                } else if run_id.as_deref() == Some("auto-title:fresh") {
                    titled = true;
                }
            }
            event_bus::EventKind::Diagnostic(d) => {
                assert_ne!(d.code, "CacheRegression", "{d:?}")
            }
            _ => {}
        }
    }
    assert!(
        usage[1].1 >= usage[0].0,
        "the turn after the title reuses the entire prior input: {usage:?}"
    );
    provider.assert_drained();
    core.runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    core.runtime.wait(run).await.unwrap();
    core.shutdown().await.unwrap();
}

/// A lane whose project defines `quick`: its title is asked of the quick model in a request of
/// its own, so the lane root's requests stay append-only with the same model, settings and tools,
/// and the lane's turn after the title reuses the provider's input-derived cache. This wire
/// carries no affinity field, so affinity is the run each request is reported under.
/// The lead's own message is titled too, so requests are told apart by content and run identity.
#[tokio::test(flavor = "multi_thread")]
async fn a_quick_lane_title_request_leaves_the_lane_roots_prefix_and_affinity_intact_on_the_production_wire()
 {
    let project = cache::Project::new();
    let provider = cache::Provider::new().await;
    let quick_model = "mock-quick";
    let objective = "Keep the sent prefix";
    let mut config = cache::configuration(&provider);
    let route = config.routing.routes["worker"].clone();
    config.routing.routes.insert("orchestrator".into(), route);
    add_quick(&mut config, quick_model);
    let root = project.root().canonicalize().unwrap();
    let user = root.join("user");
    std::fs::create_dir_all(&user).unwrap();
    let store = SidebarStore::new(user.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(StateProject::new("p"), "repo", &root)
        .unwrap();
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

    // One answer for the lead's turn and one for its title, whichever is asked first.
    provider.enqueue(vec![cache::answer(), cache::answer()]);
    let lead: runtime::RunId = {
        let send = SendChat {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("lead").unwrap(),
            submission_id: SubmissionId::new("00000000-0000-4000-8000-000000000031").unwrap(),
            composer_role: ComposerRole::Orchestrator,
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
    cache::through(&mut h.receiver, lead, AgentRunPhase::Waiting).await;
    let mut completions = Vec::new();
    completed(&mut provider_events, &mut completions, "auto-title:lead", 1).await;

    // The lane's turn and its title, plus a turn the lane's start may wake the lead for.
    provider.enqueue(vec![cache::answer(), cache::answer(), cache::answer()]);
    let lane = core
        .runtime
        .open_lane(
            lead,
            "cache-lane",
            serde_json::from_value(serde_json::json!({
                "objective": objective, "inputs": [], "deliverables": ["patch"],
                "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
                "report_policy": "attached"
            }))
            .unwrap(),
        )
        .unwrap();
    cache::through(&mut h.receiver, lane.root_run_id, AgentRunPhase::Waiting).await;
    let title_run = format!("auto-title:{}", lane.thread_id);
    completed(&mut provider_events, &mut completions, &title_run, 1).await;

    provider.enqueue(vec![cache::answer(), cache::answer()]);
    core.runtime
        .send_message(lane.root_run_id, "Continue after the title".into())
        .unwrap();
    cache::through(&mut h.receiver, lane.root_run_id, AgentRunPhase::Waiting).await;
    let lane_run = lane.root_run_id.to_string();
    completed(&mut provider_events, &mut completions, &lane_run, 2).await;

    let (lane_requests, titles): (Vec<_>, Vec<_>) = provider
        .requests()
        .into_iter()
        .filter(|request| {
            let text = request.to_string();
            text.contains("Agent-authored lane brief from")
                || (text.contains("concise thread title") && text.contains(objective))
        })
        .partition(|request| {
            request["messages"]
                .to_string()
                .contains("Agent-authored lane brief from")
        });
    assert_eq!(titles.len(), 1, "{titles:?}");
    assert_eq!(titles[0]["model"], quick_model);
    assert!(
        titles[0]
            .get("tools")
            .and_then(|tools| tools.as_array())
            .is_none_or(Vec::is_empty),
        "the title request offers no tools"
    );
    assert_eq!(lane_requests.len(), 2);
    for request in &lane_requests {
        assert_eq!(request["model"], provider.model());
        assert!(!request.to_string().contains("concise thread title"));
    }
    cache::assert_frozen(&provider, &lane_requests);
    let of_run = |id: &str| -> Vec<_> {
        completions
            .iter()
            .filter(|(run, ..)| run.as_deref() == Some(id))
            .collect()
    };
    assert_eq!(of_run(&title_run).len(), 1);
    let lane_usage = of_run(&lane_run);
    assert_eq!(lane_usage.len(), 2);
    assert!(
        lane_usage[1].2 >= lane_usage[0].1,
        "the turn after the title reuses the entire prior input: {lane_usage:?}"
    );
    for run in [lane.root_run_id, lead] {
        core.runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        core.runtime.wait(run).await.unwrap();
    }
    core.shutdown().await.unwrap();
}
