use super::*;
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use workbench_protocol::{
    commands::{CommandDisposition, CommandReply, ForkSeed},
    envelope::{Provenance, Surface},
    errors::{ErrorCode, WorkbenchError},
    events::{SnapshotItem, Subscribe, SubscriptionScope, UiEvent},
    namespaces::{ConversationCommand, ConversationQuery, ConversationReply, WorkspaceEvent},
    queries::{HistoryDirection, ReadCommittedHistory},
    views::{BranchOrigin, CommittedMessage, MessageRole},
};

struct BranchWorld {
    project: cache::Project,
    provider: cache::Provider,
}

impl BranchWorld {
    async fn new() -> Self {
        let project = cache::Project::new();
        let user = project.root().join("user");
        std::fs::create_dir_all(&user).unwrap();
        let store = SidebarStore::new(user.join("sidebar.json"));
        let mut document = SidebarDocument::default();
        document
            .sidebar
            .add_project(StateProject::new("p"), "repo", project.root())
            .unwrap();
        let other = project.root().join("another-project");
        std::fs::create_dir(&other).unwrap();
        document
            .sidebar
            .add_project(StateProject::new("other"), "other", &other)
            .unwrap();
        document
            .sidebar
            .create_thread(
                StateThread::new("source"),
                StateProject::new("p"),
                "Source conversation",
            )
            .unwrap();
        document
            .sidebar
            .create_thread(
                StateThread::new("taken"),
                StateProject::new("p"),
                "ordinary thread",
            )
            .unwrap();
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
        Self {
            project,
            provider: cache::Provider::new(false).await,
        }
    }

    async fn open(&self, bus: Arc<event_bus::EventBus>) -> BootstrappedHost {
        let root = self.project.root().canonicalize().unwrap();
        let user = root.join("user");
        let mut config = cache::configuration(&self.provider);
        let quick_model = "mock-quick";
        config
            .providers
            .get_mut("fixture")
            .unwrap()
            .models
            .push(config::ModelEntryConfig::enabled(quick_model));
        config.routing.routes.insert(
            "quick".into(),
            vec![config::RouteCandidateConfig {
                profile: "fixture".into(),
                model: Some(quick_model.into()),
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
        let model = workbench_host::bootstrap::models::compose_production_model(
            &config,
            &workbench_host::bootstrap::models::ProductionModel {
                load_options: config::LoadOptions {
                    user_config_dir: Some(user.clone()),
                    ..Default::default()
                },
                credential_store: self.project.secrets.clone(),
                bus,
                env: Arc::new(routing::MapEnv::from_iter([(
                    "MCP_CACHE_KEY",
                    "fixture-key",
                )])),
                model_catalog_dir: Some(test_support::model_catalog_dir()),
            },
        )
        .unwrap();
        BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: user,
                project_root: root,
                ownership_root: self.project.sockets().to_path_buf(),
            },
            TestSeams {
                model,
                sandbox: Arc::new(Unisolated),
            },
        )
        .await
        .unwrap()
    }

    fn answer(&self, text: &str) {
        self.provider.enqueue(vec![cache::Step::Text(text.into())]);
    }
}

fn command(
    core: &BootstrappedHost,
    c: ConversationCommand,
) -> Result<CommandReply, WorkbenchError> {
    core.host
        .lock()
        .unwrap()
        .handle_command(Command::Conversation(c), local_desktop())
}

fn branch_into(project: &str, thread: &str, point: &ForkSeed) -> ConversationCommand {
    ConversationCommand::BranchThread {
        project: ProjectId::new(project).unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        fork_seed: point.clone(),
    }
}

fn input(thread: &str, id: &str, text: &str) -> SendChat {
    SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new(id).unwrap(),
        composer_role: ComposerRole::Worker,
        text: text.into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    }
}

fn send(core: &BootstrappedHost, input: SendChat) -> workbench_protocol::ids::RunId {
    let reply = command(core, ConversationCommand::SendChat(input)).unwrap();
    assert_eq!(reply.disposition, CommandDisposition::Accepted);
    reply.run_id.unwrap()
}

async fn unopened_branch(world: &BranchWorld) -> BootstrappedHost {
    let mut core = world.open(Arc::new(event_bus::EventBus::new(256))).await;
    let mut turns = CompletedTurns::observe(&core);
    world.answer("saved reply");
    let source = send(&core, input("source", "seed", "source input"));
    let row = turns.next(&mut core, "source", &source).await;
    let point = ForkSeed {
        source_run_id: row.run,
        context_len: row.context_len.unwrap(),
    };
    assert_eq!(
        command(&core, branch_into("p", "child", &point)).unwrap(),
        CommandReply::accepted()
    );
    core
}

fn subscribe_after_refresh(core: &BootstrappedHost) -> workbench_host::subscriptions::Subscription {
    let projection = core.host.lock().unwrap().projection().clone();
    // Subscribe may take its snapshot from the last published models during a
    // concurrent refresh. Finish a refresh after fixture writes before checking
    // the initial page; a direct SQLite write doesn't wake the projection.
    projection.refresh().unwrap();
    projection
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap()
}

struct CompletedTurns {
    events: event_bus::EventReceiver,
    last: std::collections::HashMap<workbench_protocol::ids::RunId, u64>,
}

impl CompletedTurns {
    fn observe(core: &BootstrappedHost) -> Self {
        Self {
            events: core.runtime.event_bus().subscribe(),
            last: Default::default(),
        }
    }

    async fn next(
        &mut self,
        core: &mut BootstrappedHost,
        thread: &str,
        run: &workbench_protocol::ids::RunId,
    ) -> CommittedMessage {
        use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};
        use workbench_protocol::wire::MessageCount;
        let last = self.last.entry(run.clone()).or_default();
        let count = loop {
            match self.events.recv().await.unwrap().kind {
                EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
                    run_id,
                    context_len,
                }) if run_id == run.as_str() && context_len > *last => {
                    break context_len;
                }
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Done | AgentRunPhase::Stopped | AgentRunPhase::Error,
                    reason,
                    ..
                }) if run_id == run.as_str() => {
                    panic!("run ended before turn completion: {reason:?}")
                }
                _ => {}
            }
        };
        *last = count;
        // The recorder and this fixture hear the same event asynchronously.
        // Its barrier ACK includes the already published boundary, unlike a
        // writer-only barrier or a notification from direct event writes.
        core.flush_retention_events_for_test().unwrap();
        history(core, thread)
            .into_iter()
            .find(|row| {
                row.run == *run
                    && row.role == MessageRole::TurnBoundary
                    && row.context_len == Some(MessageCount(count))
            })
            .expect("the saved boundary is in the ordinary committed history query")
    }
}

fn history(core: &BootstrappedHost, thread: &str) -> Vec<CommittedMessage> {
    let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) = core
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("read").unwrap(),
            &Query::Conversation(ConversationQuery::ReadCommittedHistory(
                ReadCommittedHistory {
                    direction: HistoryDirection::Backward,
                    thread: ThreadId::new(thread).unwrap(),
                    run: None,
                    page: PageRequest::default(),
                },
            )),
            &local_desktop(),
        )
        .unwrap()
    else {
        panic!("expected committed history")
    };
    assert!(page.next_cursor.is_none());
    page.items
}

fn db_counts(core: &BootstrappedHost) -> (u64, u64, u64, u64, u64) {
    let db = rusqlite::Connection::open_with_flags(
        &core.storage_config().db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT (SELECT COUNT(*) FROM threads), (SELECT COUNT(*) FROM thread_runs), \
        (SELECT COUNT(*) FROM run_contexts), (SELECT COUNT(*) FROM host_input_receipts), \
        (SELECT COUNT(*) FROM host_chat_submissions)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

pub(super) fn assert_lane_cannot_be_branch_source(
    core: &BootstrappedHost,
    run: runtime::RunId,
    lane_thread: &str,
) {
    // A client that opens the lane's thread cold learns it is a lane from the summary itself.
    let sub = subscribe_after_refresh(core);
    let summary = sub
        .started
        .initial_page
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find_map(|item| match item {
            SnapshotItem::Thread(t) if t.id.as_str() == lane_thread => Some(t),
            _ => None,
        })
        .expect("the lane's thread is in the cold snapshot");
    assert!(summary.lane, "{summary:?}");
    assert!(
        sub.started.initial_page.as_ref().unwrap().items.iter().any(
            |item| matches!(item, SnapshotItem::Thread(t) if t.id.as_str() == "lead" && !t.lane)
        ),
        "an ordinary thread is not marked as a lane"
    );
    drop(sub);

    let point = ForkSeed {
        source_run_id: workbench_protocol::ids::RunId::new(run.to_string()).unwrap(),
        // Scope is rejected before a saved boundary is inspected.
        context_len: workbench_protocol::wire::MessageCount(2),
    };
    let refused = command(core, branch_into("p", "not-a-lane-fork", &point)).unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert!(refused.message.contains("belongs to a lane"), "{refused:?}");
    assert!(
        core.runtime
            .with_storage_reader(|db| db.thread("not-a-lane-fork"))
            .unwrap()
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_turn_branch_preserves_both_production_wire_prefixes() {
    let world = BranchWorld::new().await;
    let bus = Arc::new(event_bus::EventBus::new(256));
    let mut provider_events = bus.subscribe();
    let mut core = world.open(bus).await;
    let mut turns = CompletedTurns::observe(&core);
    world.answer("S1 first source reply");
    let source = send(&core, input("source", "s1", "S1 shared input"));
    let first = turns.next(&mut core, "source", &source).await;
    world.answer("S2 source-only reply");
    assert_eq!(
        send(&core, input("source", "s2", "S2 source-only input")),
        source
    );
    let second = turns.next(&mut core, "source", &source).await;

    let mut sub = subscribe_after_refresh(&core);
    let before = db_counts(&core);
    let live_runs = core.runtime.list_agents().len();
    let provider_count = world.provider.requests().len();
    assert_eq!(provider_count, 2);
    let rows = history(&core, "source");
    let saved = rows
        .iter()
        .find(|row| row.role == MessageRole::TurnBoundary)
        .unwrap();
    assert_eq!(*saved, first);
    let point = ForkSeed {
        source_run_id: saved.run.clone(),
        context_len: saved.context_len.unwrap(),
    };
    let branch = branch_into("p", "child", &point);
    let reply = command(&core, branch.clone()).unwrap();
    assert_eq!(reply, CommandReply::accepted());
    assert_eq!(
        command(&core, branch.clone()).unwrap().disposition,
        CommandDisposition::AlreadyApplied
    );
    assert_eq!(
        db_counts(&core),
        (before.0 + 1, before.1, before.2, before.3, before.4)
    );
    assert_eq!(core.runtime.list_agents().len(), live_runs);
    assert!(history(&core, "child").is_empty());
    assert_eq!(world.provider.requests().len(), provider_count);
    loop {
        if let UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) =
            sub.recv().await.unwrap().event
            && thread.id.as_str() == "child"
        {
            assert_eq!(
                thread.branch_origin,
                Some(BranchOrigin {
                    parent_thread: ThreadId::new("source").unwrap(),
                    point: point.clone(),
                })
            );
            assert_eq!(thread.title, "Source conversation (fork)");
            break;
        }
    }
    drop(sub);

    let different_point = ForkSeed {
        context_len: second.context_len.unwrap(),
        ..point.clone()
    };
    let unpublished = ForkSeed {
        context_len: workbench_protocol::wire::MessageCount(point.context_len.get() + 1),
        ..point.clone()
    };
    for (request, expected) in [
        (
            branch_into("p", "child", &different_point),
            ErrorCode::Conflict,
        ),
        (branch_into("p", "taken", &point), ErrorCode::Conflict),
        (branch_into("p", "source", &point), ErrorCode::Conflict),
        (
            branch_into("p", "bad", &unpublished),
            ErrorCode::InvalidRequest,
        ),
        (branch_into("other", "bad", &point), ErrorCode::NotFound),
        (
            ConversationCommand::CreateExecution(SendChat {
                fork_seed: Some(unpublished),
                ..input("bad", "bad", "invalid")
            }),
            ErrorCode::InvalidRequest,
        ),
        (
            ConversationCommand::SendChat(SendChat {
                fork_seed: Some(different_point),
                ..input("child", "wrong-seed", "invalid")
            }),
            ErrorCode::Conflict,
        ),
        (
            ConversationCommand::SendChat(SendChat {
                composer_role: ComposerRole::Orchestrator,
                ..input("child", "wrong-role", "invalid")
            }),
            ErrorCode::InvalidRequest,
        ),
    ] {
        assert_eq!(command(&core, request).unwrap_err().code, expected);
    }
    assert_eq!(
        db_counts(&core),
        (before.0 + 1, before.1, before.2, before.3, before.4)
    );
    assert_eq!(world.provider.requests().len(), 2);

    world.answer("F1 first branch reply");
    let f1 = input("child", "f1", "F1 branch-only input");
    let child = send(&core, f1.clone());
    turns.next(&mut core, "child", &child).await;
    assert_eq!(
        command(&core, branch).unwrap().disposition,
        CommandDisposition::AlreadyApplied
    );
    let duplicate = command(&core, ConversationCommand::SendChat(f1)).unwrap();
    assert_eq!(duplicate.disposition, CommandDisposition::AlreadyApplied);
    assert_eq!(duplicate.run_id, Some(child.clone()));
    assert_eq!(world.provider.requests().len(), 3);
    world.answer("F2 second branch reply");
    // After the child has its own checkpoint, the composer does not select
    // a new role or reapply the reserved seed: deliver to the existing root.
    assert_eq!(
        send(
            &core,
            SendChat {
                composer_role: ComposerRole::Orchestrator,
                ..input("child", "f2", "F2 branch-only input")
            },
        ),
        child
    );
    turns.next(&mut core, "child", &child).await;
    world.answer("S3 third source reply");
    assert_eq!(
        send(&core, input("source", "s3", "S3 source-only input")),
        source
    );
    turns.next(&mut core, "source", &source).await;

    // A new connection opening the sent branch: its cold snapshot carries the lineage, and its
    // own history holds its two turns and nothing of the parent's. Reading asks no model.
    {
        let sub = subscribe_after_refresh(&core);
        let cold = sub
            .started
            .initial_page
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find_map(|item| match item {
                SnapshotItem::Thread(t) if t.id.as_str() == "child" => Some(t),
                _ => None,
            })
            .expect("the sent branch is in the cold snapshot");
        assert_eq!(
            cold.branch_origin,
            Some(BranchOrigin {
                parent_thread: ThreadId::new("source").unwrap(),
                point: point.clone(),
            })
        );
        drop(sub);
        let own = history(&core, "child");
        let own_text = format!("{own:?}");
        assert!(own_text.contains("F1 branch-only input"), "{own_text}");
        assert!(own_text.contains("F2 branch-only input"), "{own_text}");
        for parent_only in ["S1 shared input", "S2 source-only", "S3 source-only"] {
            assert!(!own_text.contains(parent_only), "{parent_only}: {own_text}");
        }
        assert_eq!(
            own.iter()
                .filter(|row| row.role == MessageRole::TurnBoundary)
                .count(),
            2
        );
        assert_eq!(world.provider.requests().len(), 5);
    }

    // A second branch of the same turn is a sibling: accepted, one more thread, nothing run.
    let threads = db_counts(&core).0;
    assert_eq!(
        command(&core, branch_into("p", "sibling", &point)).unwrap(),
        CommandReply::accepted()
    );
    assert_eq!(db_counts(&core).0, threads + 1);
    assert!(history(&core, "sibling").is_empty());
    assert_eq!(world.provider.requests().len(), 5);

    let requests = world.provider.requests();
    assert_eq!(requests.len(), 5);
    let [s1, s2, f1, f2, s3] = requests.as_slice() else {
        unreachable!()
    };
    for (prior, next) in [(s1, s2), (s1, f1), (f1, f2), (s2, s3)] {
        assert_append_only(CacheProtocol::OpenAi, prior, next).unwrap();
    }
    let mut through_boundary = s2.clone();
    let messages = through_boundary["messages"].as_array_mut().unwrap();
    let next = messages.pop().unwrap();
    assert_eq!(next["role"], "user");
    assert!(next.to_string().contains("S2 source-only input"));
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "assistant");
    assert!(last.to_string().contains("S1 first source reply"));
    assert_append_only(CacheProtocol::OpenAi, &through_boundary, f1).unwrap();
    assert!(!f2["messages"].to_string().contains("S2 source-only"));
    assert!(!s3["messages"].to_string().contains("branch-only"));
    assert!(f1["messages"].to_string().contains("F1 branch-only input"));
    assert!(f2["messages"].to_string().contains("F2 branch-only input"));
    assert!(s3["messages"].to_string().contains("S3 source-only input"));

    let mut usage = vec![];
    eprintln!("matching usage to source and child requests");
    completed(&mut provider_events, &mut usage, source.as_str(), 3).await;
    completed(&mut provider_events, &mut usage, child.as_str(), 2).await;
    let by_run = |run: &str| {
        usage
            .iter()
            .filter_map(|(id, input, cached)| {
                (id.as_deref() == Some(run)).then_some((*input, *cached))
            })
            .collect::<Vec<_>>()
    };
    let s = by_run(source.as_str());
    let f = by_run(child.as_str());
    eprintln!("production (input, cached): source={s:?}; fork={f:?}");
    assert!(f[0].1 > s[0].0 && s[0].0 > 0, "source={s:?}; fork={f:?}");
    assert!(
        s[1].1 >= s[0].0 && s[2].1 >= s[1].0 && f[1].1 >= f[0].0,
        "source={s:?}; fork={f:?}"
    );
    // A thread whose lineage says lane but that the lane ledger does not list (the ledger
    // row is gone, the lineage stays for good) is a lane's thread all the same: the summary
    // says so and the branch is refused for the same reason.
    {
        let db = rusqlite::Connection::open(&core.storage_config().db_path).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(30)).unwrap();
        let changed = db
            .execute(
                "UPDATE threads SET lineage_kind = 'lane' WHERE thread_id = 'source'",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
    let sub = subscribe_after_refresh(&core);
    let summary = sub
        .started
        .initial_page
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find_map(|item| match item {
            SnapshotItem::Thread(t) if t.id.as_str() == "source" => Some(t),
            _ => None,
        })
        .expect("the thread is in the snapshot");
    assert!(summary.lane, "{summary:?}");
    drop(sub);
    let refused = command(&core, branch_into("p", "from-lane", &point)).unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert!(refused.message.contains("lane"), "{refused:?}");
    core.shutdown().await.unwrap();
    // Shutdown joins auxiliary work, including any title task accidentally
    // spawned by the first child input when a quick model is configured.
    assert_eq!(world.provider.requests().len(), 5);
    assert_eq!(
        SidebarStore::new(world.project.root().join("user/sidebar.json"))
            .read_unlocked()
            .unwrap()
            .sidebar
            .threads
            .into_iter()
            .find(|t| t.id == StateThread::new("child"))
            .unwrap()
            .title,
        "Source conversation (fork)"
    );
    world.provider.assert_drained();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_first_fork_role_leaves_attachment_discardable() {
    use workbench_protocol::commands::{CommandResult, ModelPreference};
    use workbench_protocol::namespaces::ConversationResult;
    let world = BranchWorld::new().await;
    let mut core = unopened_branch(&world).await;
    let (project, thread) = (
        ProjectId::new("p").unwrap(),
        ThreadId::new("child").unwrap(),
    );
    const IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a1VsAAAAASUVORK5CYII=";
    let result = command(
        &core,
        ConversationCommand::BeginAttachment {
            project,
            thread,
            client_upload_id: "first-branch-draft".into(),
            filename: "test.png".into(),
            media_type_hint: "image/png".into(),
            byte_length: 68,
        },
    )
    .unwrap();
    let Some(CommandResult::Conversation(ConversationResult::AttachmentBegun {
        upload_id, ..
    })) = result.result.as_deref()
    else {
        panic!("expected an upload id: {result:?}");
    };
    command(
        &core,
        ConversationCommand::AppendAttachment {
            upload_id: upload_id.clone(),
            offset: 0,
            data_base64: IMAGE.into(),
        },
    )
    .unwrap();
    command(
        &core,
        ConversationCommand::FinishAttachment {
            upload_id: upload_id.clone(),
        },
    )
    .unwrap();

    let draft = SendChat {
        attachments: vec![upload_id.clone()],
        ..input("child", "first-child", "a draft with an attachment")
    };
    let before = db_counts(&core);
    let rejected = command(
        &core,
        ConversationCommand::SendChat(SendChat {
            composer_role: ComposerRole::Orchestrator,
            model_preference: Some(ModelPreference {
                profile: "fixture".into(),
                model: Some("mock-quick".into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..draft.clone()
        }),
    )
    .unwrap_err();
    assert_eq!(rejected.code, ErrorCode::InvalidRequest);
    assert!(
        rejected.message.contains("reserved branch role"),
        "{rejected:?}"
    );
    assert!(
        SidebarStore::new(world.project.root().join("user/sidebar.json"))
            .read_unlocked()
            .unwrap()
            .sidebar
            .threads
            .into_iter()
            .find(|t| t.id == StateThread::new("child"))
            .unwrap()
            .model_preference
            .is_none()
    );

    command(
        &core,
        ConversationCommand::DiscardAttachment {
            attachment_id: upload_id.clone(),
        },
    )
    .unwrap();
    // Discard can return success for a sent attachment without deleting it.
    // Sending this reference again must therefore fail at the reference lookup.
    let discarded = command(&core, ConversationCommand::SendChat(draft)).unwrap_err();
    assert_eq!(discarded.code, ErrorCode::NotFound);
    assert!(discarded.message.contains("attachment"), "{discarded:?}");
    assert_eq!(db_counts(&core), before);
    assert!(history(&core, "child").is_empty());
    assert_eq!(world.provider.requests().len(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_chat_can_start_the_root_of_an_unopened_branch() {
    use workbench_protocol::{
        commands::{CommandResult, StopChat, SubmitGoal},
        ids::{ClientId, InvocationId},
        namespaces::{
            ExecutionCommand, ExecutionResult,
            execution::invocation::{InvocationOwnership, InvocationRole, StartInvocation},
        },
    };
    let world = BranchWorld::new().await;
    let mut core = unopened_branch(&world).await;
    let thread = ThreadId::new("child").unwrap();
    let cli_id = ClientId::new("branch-cli").unwrap();
    let _cli_connection = core.host.lock().unwrap().connections().open(cli_id.clone());
    let cli = Provenance::human(Surface::Cli, cli_id);
    let goal = SubmitGoal {
        project: ProjectId::new("p").unwrap(),
        thread: thread.clone(),
        objective: "check the source reply".into(),
        references: vec![],
        constraints: vec![],
        delegation: None,
        thread_review: None,
    };
    let submit_goal = Command::Execution(ExecutionCommand::SubmitGoal(goal.clone()));
    let invocation = |name, role| {
        Command::Execution(ExecutionCommand::StartInvocation(StartInvocation {
            invocation: InvocationId::new(name).unwrap(),
            project_root: world.project.root().to_string_lossy().into_owned(),
            role,
            prompt: "follow up from CLI on the saved chat".into(),
            thread: Some(thread.clone()),
        }))
    };
    let worker = invocation("worker", InvocationRole::Worker);
    let reviewer = invocation("reviewer", InvocationRole::Reviewer);
    let before = db_counts(&core);
    for (request, who) in [
        (submit_goal.clone(), local_desktop()),
        (
            Command::Conversation(ConversationCommand::CreateGoal(goal)),
            local_desktop(),
        ),
        (worker.clone(), cli.clone()),
        (worker.clone(), cli.clone()),
        (reviewer.clone(), cli.clone()),
        (reviewer, cli.clone()),
    ] {
        let rejected = core
            .host
            .lock()
            .unwrap()
            .handle_command(request, who)
            .unwrap_err();
        assert_eq!(rejected.code, ErrorCode::InvalidRequest);
        assert!(
            rejected.message.contains("send a chat message"),
            "{rejected:?}"
        );
    }
    assert_eq!(db_counts(&core), before);
    assert!(history(&core, "child").is_empty());
    assert_eq!(world.provider.requests().len(), 1);

    // A binding left by a first send that stopped before saving context does
    // not make the reserved fork eligible for an unseeded CLI start.
    rusqlite::Connection::open(&core.storage_config().db_path)
        .unwrap()
        .execute(
            "UPDATE threads SET root_run_id='00000000-0000-4000-8000-000000000041' WHERE thread_id='child'",
            [],
        )
        .unwrap();
    assert!(core.runtime.latest_chat_run("child").unwrap().is_none());
    let rejected = core
        .host
        .lock()
        .unwrap()
        .handle_command(worker.clone(), cli.clone())
        .unwrap_err();
    assert_eq!(rejected.code, ErrorCode::InvalidRequest);
    assert!(rejected.message.contains("send a chat message"));
    assert_eq!(db_counts(&core), before);
    assert!(history(&core, "child").is_empty());
    assert_eq!(world.provider.requests().len(), 1);

    let mut turns = CompletedTurns::observe(&core);
    world.answer("child began from inherited history");
    let child = send(&core, input("child", "first-child", "begin with chat"));
    turns.next(&mut core, "child", &child).await;

    world.provider.enqueue(vec![
        cache::Step::Text("the source replied with 'saved reply'".into()),
        cache::call_with(
            "submit_goal_check",
            // SubmitGoal creates epoch 0, delivering its input advances it,
            // and the first automatic self-check advances it once more.
            serde_json::json!({"epoch":2,"checks":[{"criterion":0,"met":true,"evidence":"Compared the first assistant reply, saved reply."}]}),
        ),
        cache::Step::Text("confirmed the saved reply".into()),
    ]);
    let accepted = core
        .host
        .lock()
        .unwrap()
        .handle_command(submit_goal, local_desktop())
        .unwrap();
    assert_eq!(accepted.run_id, Some(child.clone()));
    turns.next(&mut core, "child", &child).await;

    core.host
        .lock()
        .unwrap()
        .handle_command(
            Command::Execution(ExecutionCommand::StopChat(StopChat::root_only(
                thread.clone(),
                child.clone(),
            ))),
            local_desktop(),
        )
        .unwrap();
    let child_runtime = child.as_str().parse().unwrap();
    assert_eq!(
        core.runtime.wait(child_runtime).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert_eq!(
        core.runtime.latest_chat_run("child").unwrap(),
        Some(child_runtime)
    );

    core.flush_retention_events_for_test().unwrap();
    let before = db_counts(&core);
    let before_history = history(&core, "child");
    let before_requests = world.provider.requests().len();
    for (name, role) in [
        ("cold-orchestrator", InvocationRole::Orchestrator),
        ("cold-explorer", InvocationRole::Explorer),
        ("cold-reviewer", InvocationRole::Reviewer),
        ("cold-web", InvocationRole::WebResearcher),
        ("cold-planner", InvocationRole::Planner),
        ("cold-advisor", InvocationRole::Advisor),
    ] {
        let rejected = core
            .host
            .lock()
            .unwrap()
            .handle_command(invocation(name, role), cli.clone())
            .unwrap_err();
        assert_eq!(rejected.code, ErrorCode::InvalidRequest, "{role:?}");
        assert!(
            rejected.message.contains("send a chat message"),
            "{role:?}: {rejected:?}"
        );
    }
    assert_eq!(db_counts(&core), before);
    assert_eq!(history(&core, "child"), before_history);
    assert_eq!(world.provider.requests().len(), before_requests);

    world.answer("CLI can continue after the branch has saved chat");
    let started = core
        .host
        .lock()
        .unwrap()
        .handle_command(worker, cli)
        .unwrap();
    let Some(CommandResult::Execution(ExecutionResult::InvocationStarted(started))) =
        started.result.as_deref()
    else {
        panic!("expected an invocation start: {started:?}");
    };
    assert!(!started.already_started);
    assert_eq!(started.ownership, InvocationOwnership::OwnsRun);
    assert_ne!(started.run, child);
    assert_eq!(
        core.runtime
            .wait(started.run.as_str().parse().unwrap())
            .await
            .unwrap(),
        event_bus::AgentRunPhase::Done
    );
    world.provider.assert_drained();
    let requests = world.provider.requests();
    assert_eq!(requests.len(), before_requests + 1);
    let messages = requests.last().unwrap()["messages"].to_string();
    assert!(messages.contains("saved reply"), "{messages}");
    assert!(
        messages.contains("child began from inherited history"),
        "{messages}"
    );
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unopened_fork_is_project_bound_before_its_sidebar_record_is_mirrored() {
    let world = BranchWorld::new().await;
    let mut core = world.open(Arc::new(event_bus::EventBus::new(256))).await;
    let mut turns = CompletedTurns::observe(&core);
    world.answer("saved project-specific reply");
    let source = send(
        &core,
        input("source", "seed", "saved project-specific input"),
    );
    let row = turns.next(&mut core, "source", &source).await;
    let point = ForkSeed {
        source_run_id: row.run,
        context_len: row.context_len.unwrap(),
    };
    // Fail the sidebar upsert, not the durable reservation. Keep it blocked
    // across any projection retry, while allowing the runtime's root binding.
    rusqlite::Connection::open(&core.storage_config().db_path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER defer_fork_mirror BEFORE INSERT ON threads
             WHEN NEW.thread_id = 'child' AND NEW.lineage_kind = 'fork'
             BEGIN SELECT RAISE(ABORT, 'test: sidebar mirror unavailable'); END;",
        )
        .unwrap();
    let before = db_counts(&core);
    assert_eq!(
        command(&core, branch_into("p", "child", &point)).unwrap(),
        CommandReply::accepted()
    );
    assert_eq!(db_counts(&core), before, "the child has no SQLite row");
    let live_runs = core.runtime.list_agents().len();
    let child_input = input("child", "first", "child's first input");
    let wrong_project = SendChat {
        project: ProjectId::new("other").unwrap(),
        ..child_input.clone()
    };
    for request in [
        ConversationCommand::SendChat(wrong_project.clone()),
        ConversationCommand::CreateExecution(wrong_project),
    ] {
        let refusal = command(&core, request).unwrap_err();
        assert_eq!(refusal.code, ErrorCode::PermissionDenied, "{refusal:?}");
        assert!(refusal.message.contains("another project"), "{refusal:?}");
        assert_eq!(db_counts(&core), before);
        assert_eq!(core.runtime.list_agents().len(), live_runs);
        assert_eq!(world.provider.requests().len(), 1);
    }

    world.answer("child reply");
    let child = send(&core, child_input);
    turns.next(&mut core, "child", &child).await;
    let requests = world.provider.requests();
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].to_string();
    assert!(
        messages.contains("saved project-specific input"),
        "{messages}"
    );
    assert!(
        messages.contains("saved project-specific reply"),
        "{messages}"
    );
    assert!(messages.contains("child's first input"), "{messages}");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unopened_fork_is_remirrored_after_boot_and_seeded_on_another_client() {
    let world = BranchWorld::new().await;
    let mut core = world.open(Arc::new(event_bus::EventBus::new(256))).await;
    let mut turns = CompletedTurns::observe(&core);
    world.answer("original reply nevertheless stays on the source");
    let root = send(&core, input("source", "start", "history before cold fork"));
    let point = ForkSeed {
        source_run_id: root.clone(),
        context_len: turns
            .next(&mut core, "source", &root)
            .await
            .context_len
            .unwrap(),
    };
    let db = rusqlite::Connection::open(&core.storage_config().db_path).unwrap();
    db.execute("INSERT INTO thread_runs(run_id, thread_id, root_run_id, depth) VALUES ('subagent', 'source', ?1, 1)", [root.as_str()]).unwrap();
    let subagent = ForkSeed {
        source_run_id: workbench_protocol::ids::RunId::new("subagent").unwrap(),
        ..point.clone()
    };
    assert_eq!(
        command(&core, branch_into("p", "not-a-subagent-fork", &subagent))
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    drop(db);
    let request = branch_into("p", "unsent", &point);
    command(&core, request.clone()).unwrap();
    let db_path = core.storage_config().db_path.clone();
    drop(turns);
    core.shutdown().await.unwrap();
    drop(core);

    // Simulate a durable sidebar save whose lineage mirror never reached SQLite.
    rusqlite::Connection::open(&db_path).unwrap().execute(
        "UPDATE threads SET lineage_kind=NULL, parent_thread_id=NULL, fork_point_run_id=NULL, fork_point_context_len=NULL WHERE thread_id='unsent'",
        [],
    ).unwrap();
    let mut core = world.open(Arc::new(event_bus::EventBus::new(256))).await;
    let sub = subscribe_after_refresh(&core);
    let child = sub
        .started
        .initial_page
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find_map(|item| match item {
            SnapshotItem::Thread(t) if t.id.as_str() == "unsent" => Some(t),
            _ => None,
        })
        .expect("the unopened branch is in the cold snapshot");
    assert_eq!(
        child.branch_origin,
        Some(BranchOrigin {
            parent_thread: ThreadId::new("source").unwrap(),
            point: point.clone(),
        })
    );
    assert!(history(&core, "unsent").is_empty());
    assert_eq!(world.provider.requests().len(), 1);
    drop(sub);
    let mut turns = CompletedTurns::observe(&core);
    // A previous attempt may have installed the root binding and died before
    // saving any context. The binding alone must not suppress the branch seed.
    let stale_root = "00000000-0000-4000-8000-000000000041";
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE threads SET root_run_id=?1 WHERE thread_id='unsent'",
            [stale_root],
        )
        .unwrap();
    let initial = input("unsent", "new-client", "first input after boot");
    world.answer("answer to the persisted branch");
    let run = core
        .host
        .lock()
        .unwrap()
        .handle_command(
            Command::Conversation(ConversationCommand::SendChat(initial)),
            Provenance::human(
                Surface::Web,
                workbench_protocol::ids::ClientId::new("new-client").unwrap(),
            ),
        )
        .unwrap()
        .run_id
        .unwrap();
    turns.next(&mut core, "unsent", &run).await;
    assert_eq!(
        command(&core, request).unwrap().disposition,
        CommandDisposition::AlreadyApplied
    );
    let requests = world.provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("original reply nevertheless")
    );
    core.runtime
        .with_storage_reader(|db| {
            assert!(db.run_context_meta(stale_root)?.is_none());
            assert!(db.run_context_meta(run.as_str())?.is_some());
            let runs = db.runs_of_thread("unsent")?;
            assert_eq!(
                runs.iter()
                    .filter(|r| r.run_id != stale_root)
                    .map(|r| r.run_id.as_str())
                    .collect::<Vec<_>>(),
                [run.as_str()],
            );
            Ok::<_, storage::StorageError>(())
        })
        .unwrap()
        .unwrap();

    command(
        &core,
        branch_into("p", "unstarted-with-deleted-source", &point),
    )
    .unwrap();
    drop(turns);
    core.shutdown().await.unwrap();
    drop(core);
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute("INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('source','test-family',1)", []).unwrap();
    db.execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES (?1,'source','test-family')", [root.as_str()]).unwrap();
    drop(db);
    let mut core = world.open(Arc::new(event_bus::EventBus::new(256))).await;
    assert_eq!(
        command(&core, branch_into("p", "cannot-fork-deleted", &point))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    let refused = command(
        &core,
        ConversationCommand::SendChat(input(
            "unstarted-with-deleted-source",
            "blocked",
            "must not start unseeded",
        )),
    )
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotFound);
    let child = core
        .runtime
        .with_storage_reader(|db| db.thread("unstarted-with-deleted-source"))
        .unwrap()
        .flatten()
        .unwrap();
    assert!(child.root_run_id.is_none());
    assert_eq!(world.provider.requests().len(), 2);
    core.shutdown().await.unwrap();
}
