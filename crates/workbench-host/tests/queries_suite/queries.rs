use crate::common;
mod history_paging;
#[path = "../../shared-test-support/log_capture.rs"]
mod log_capture;

use event_bus::{Event, MessageEvent, UserQuestion};
use runtime::AgentRuntime;
use sandbox::approval::{ApprovalRegistry, ApprovalRequest, ApprovalState};
use std::time::Duration;
use workbench_host::CommandHost;
use workbench_protocol::namespaces::{
    ApprovalsCommand, ApprovalsEvent, ApprovalsQuery, ApprovalsReply, ConversationEvent,
    ConversationQuery, ConversationReply, ExecutionQuery, ExecutionReply, LifecycleQuery,
    LifecycleReply, ProjectionEvent, ProjectionQuery, ProjectionReply, QuestionsEvent,
    QuestionsQuery, QuestionsReply, WorkspaceQuery, WorkspaceReply,
};
use workbench_protocol::{
    commands::*, errors::ErrorCode, events::*, ids::*, queries::*, views::*, wire::*,
};

struct Fixture {
    rt: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    store: storage::Storage,
    runtime: AgentRuntime,
    host: CommandHost,
}

struct MetadataModel(&'static str);

#[async_trait::async_trait]
impl runtime::AgentModel for MetadataModel {
    fn selected_model(&self, role: runtime::Role, category: Option<&str>) -> String {
        assert_eq!(
            category,
            (role == runtime::Role::Worker).then_some("conversation")
        );
        format!("{}/{}", self.0, role.name())
    }
    fn selected_reasoning_effort(
        &self,
        role: runtime::Role,
        category: Option<&str>,
    ) -> Option<String> {
        assert_eq!(
            category,
            (role == runtime::Role::Worker).then_some("conversation")
        );
        Some("custom".into())
    }
    fn selected_attributes_for_invocation(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
    ) -> config::ModelAttributes {
        assert_eq!(
            invocation.category.as_deref(),
            (role == runtime::Role::Worker).then_some("conversation"),
        );
        config::ModelAttributes::default()
    }
    fn available_profiles(&self) -> Vec<runtime::compose::ProfileSummary> {
        vec![runtime::compose::ProfileSummary {
            name: self.0.into(),
            provider_type: model::ProviderType::OpenAiCodex,
            default_model: Some("chat".into()),
            models: vec!["chat".into()],
            effort_levels: std::collections::BTreeMap::from([(
                "chat".into(),
                vec!["low".into(), "custom".into()],
            )]),
            api_protocol: model::ApiProtocol::OpenAiCodexResponses,
            supports_fast: false,
        }]
    }
    fn route_pins(&self, _: &str) -> Vec<runtime::RoutePinRecord> {
        panic!("metadata must not inspect or pin a live run")
    }
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        panic!("metadata must not contact a provider")
    }
}

#[test]
fn model_choices_come_from_the_applied_project_model_and_are_credential_free() {
    use std::sync::Arc;
    use workbench_protocol::namespaces::settings::{ProviderKind, SettingsQuery, SettingsReply};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let root = first.path().to_path_buf();
    let runtime = common::runtime().with_project_models(Arc::new(move |path| {
        Some(Arc::new(MetadataModel(if path == root {
            "first"
        } else {
            "second"
        })))
    }));
    let host = common::host_with_two_projects(&rt, runtime.clone(), first.path(), second.path());
    for (project, expected) in [
        (common::project(), "first"),
        (ProjectId::new("project-2").unwrap(), "second"),
    ] {
        let reply = host
            .handle_query(
                &SessionId::new("metadata").unwrap(),
                &Query::Settings(SettingsQuery::ModelChoices {
                    project: project.clone(),
                }),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap();
        let QueryReply::Settings(SettingsReply::ModelChoices(catalog)) = reply else {
            panic!()
        };
        assert_eq!(catalog.project, project);
        assert_eq!(catalog.profiles[0].name, expected);
        assert_eq!(catalog.profiles[0].provider_type, ProviderKind::OpenaiCodex);
        assert_eq!(catalog.profiles[0].effort_levels["chat"], ["low", "custom"]);
        assert_eq!(catalog.worker.model, format!("{expected}/Worker"));
        assert_eq!(
            catalog.orchestrator.model,
            format!("{expected}/Orchestrator")
        );
        assert_eq!(catalog.worker.reasoning_effort.as_deref(), Some("custom"));
        // The adapter's reach is the core's judgement of the profile's protocol.
        assert_eq!(
            catalog.profiles[0].attributes,
            workbench_protocol::model_attributes::AttributeReach {
                fast: true,
                catalog: true,
                fast_not_enabled: false,
            }
        );
        let wire = serde_json::to_value(catalog).unwrap();
        assert_eq!(
            wire["profiles"][0]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            [
                "attributes",
                "default_model",
                "effort_levels",
                "models",
                "name",
                "provider_type"
            ]
        );
    }
    assert!(runtime.list_agents().is_empty());
}

#[test]
fn model_choices_resolve_automatic_routing_for_each_composer_role() {
    use std::sync::Arc;
    use workbench_protocol::namespaces::settings::{SettingsQuery, SettingsReply};

    let config = config::Config::load_standalone_text(
        r#"
version = 3

[providers.claude-personal]
type = "anthropic"
api_key_env = "TEST_ANTHROPIC_KEY"
models = ["claude-opus-5-5", "claude-sonnet-4-6"]
default_model = "claude-opus-5-5"

[routing.routes]
claude-opus = [{ profile = "claude-personal" }]
claude-sonnet = [{ profile = "claude-personal", model = "claude-sonnet-4-6" }]

[agents.orchestrator]
models = [{ route = "claude-opus", reasoning_effort = "high" }]

[agents.worker]
models = [{ route = "claude-opus" }]

[agents.worker.categories.conversation]
models = [{ route = "claude-sonnet", reasoning_effort = "medium" }]
"#,
    )
    .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let model = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(dir.path().join("credentials"))
                    .unwrap(),
            ),
            event_bus: None,
            env: Arc::new(routing::MapEnv::from_iter([(
                "TEST_ANTHROPIC_KEY",
                "fixture-not-a-real-key",
            )])),
            catalog: model::ModelCatalog::new(),
            factory: Default::default(),
        },
        Some(dir.path().join("catalog")),
    )
    .unwrap();
    let runtime = common::runtime().with_project_models(Arc::new(move |_| Some(model.clone())));
    let host = common::host_with_project(&rt, runtime, dir.path());

    let reply = host
        .handle_query(
            &SessionId::new("metadata").unwrap(),
            &Query::Settings(SettingsQuery::ModelChoices {
                project: common::project(),
            }),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap();
    let QueryReply::Settings(SettingsReply::ModelChoices(catalog)) = reply else {
        panic!("{reply:?}")
    };
    assert_eq!(
        catalog.orchestrator.model,
        "claude-personal/claude-opus-5-5"
    );
    assert_eq!(
        catalog.orchestrator.reasoning_effort.as_deref(),
        Some("high")
    );
    assert_eq!(catalog.worker.model, "claude-personal/claude-sonnet-4-6");
    assert_eq!(catalog.worker.reasoning_effort.as_deref(), Some("medium"));
}

impl Fixture {
    fn new() -> Self {
        Self::with_runtime(tokio::runtime::Runtime::new().unwrap())
    }
    fn with_runtime(rt: tokio::runtime::Runtime) -> Self {
        Self::with_runtime_and_bus_capacity(rt, 64)
    }
    fn with_runtime_and_bus_capacity(rt: tokio::runtime::Runtime, capacity: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, store) = common::runtime_with_store_and_bus_capacity(dir.path(), capacity);
        let host = common::host_with_project(&rt, runtime.clone(), dir.path());
        let f = Self {
            rt,
            dir,
            store,
            runtime,
            host,
        };
        f.thread("thread-1", "run-1", "First");
        f
    }
    fn with_history(seed: impl FnOnce(&storage::Storage, &std::path::Path)) -> Self {
        Self::with_history_on(tokio::runtime::Runtime::new().unwrap(), seed)
    }
    fn with_history_on(
        rt: tokio::runtime::Runtime,
        seed: impl FnOnce(&storage::Storage, &std::path::Path),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (runtime, store) = common::runtime_with_store_and_bus_capacity(dir.path(), 64);
        seed_thread(&store, dir.path(), "thread-1", "run-1", "First");
        seed(&store, dir.path());
        let host = common::host_with_project(&rt, runtime.clone(), dir.path());
        Self {
            rt,
            dir,
            store,
            runtime,
            host,
        }
    }
    fn thread(&self, thread: &str, run: &str, title: &str) {
        seed_thread(&self.store, self.dir.path(), thread, run, title);
    }
    fn query(&self, query: Query) -> QueryReply {
        self.host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &query,
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
    }
    fn subscribe(&self) -> workbench_host::subscriptions::Subscription {
        self.host
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap()
    }
    fn tombstone(&self) {
        let db = rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap();
        db.execute("INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('thread-1','family',1)", []).unwrap();
        db.execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('run-1','thread-1','family')", []).unwrap();
    }
}
fn seed_thread(
    store: &storage::Storage,
    root: &std::path::Path,
    thread: &str,
    run: &str,
    title: &str,
) {
    seed_thread_in(store, &common::project(), root, thread, run, title);
}
fn seed_thread_in(
    store: &storage::Storage,
    project: &ProjectId,
    root: &std::path::Path,
    thread: &str,
    run: &str,
    title: &str,
) {
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: thread.into(),
            project_id: Some(project.to_string()),
            project_root: Some(root.to_string_lossy().into_owned()),
            title: Some(title.into()),
            root_run_id: Some(run.into()),
            ..Default::default()
        }])
        .unwrap();
    store
        .handle()
        .upsert_run_context(&storage::RunContextRecord {
            run_id: run.into(),
            role: "worker".into(),
            name: format!("chat:Worker:{thread}"),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "done".into(),
            restorable: false,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        })
        .unwrap();
}
fn pending() -> PendingQuery {
    PendingQuery {
        thread: None,
        pending_only: true,
        page: PageRequest::default(),
    }
}
fn history(page: PageRequest) -> Query {
    Query::Conversation(ConversationQuery::ReadCommittedHistory(
        ReadCommittedHistory {
            direction: Default::default(),
            thread: ThreadId::new("thread-1").unwrap(),
            run: None,
            page,
        },
    ))
}

#[test]
fn queries_page_by_snapshot_and_refuse_reused_or_stale_cursors() {
    let f = Fixture::new();
    for i in 2..=5 {
        f.thread(&format!("thread-{i}"), &format!("run-{i}"), "next");
    }
    let first = ListThreads {
        project: common::project(),
        page: PageRequest {
            cursor: None,
            limit: 2,
        },
    };
    let QueryReply::Workspace(WorkspaceReply::Threads(a)) =
        f.query(Query::Workspace(WorkspaceQuery::ListThreads(first.clone())))
    else {
        panic!()
    };
    assert_eq!(a.items.len(), 2);
    let mut next = first.clone();
    next.page.cursor = a.next_cursor.clone();
    let QueryReply::Workspace(WorkspaceReply::Threads(b)) =
        f.query(Query::Workspace(WorkspaceQuery::ListThreads(next.clone())))
    else {
        panic!()
    };
    assert_eq!(b.snapshot_revision, a.snapshot_revision);
    assert!(a.items.iter().all(|a| b.items.iter().all(|b| a.id != b.id)));
    let foreign = f
        .host
        .handle_query(
            &SessionId::new("session").unwrap(),
            &Query::Workspace(WorkspaceQuery::ListProjects(next.page.clone())),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap_err();
    assert_eq!(foreign.code, ErrorCode::Conflict);
    f.thread("thread-6", "run-6", "new");
    let stale = f
        .host
        .handle_query(
            &SessionId::new("session").unwrap(),
            &Query::Workspace(WorkspaceQuery::ListThreads(next)),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::Conflict);
    for limit in [0, 201, u32::MAX] {
        assert!(
            f.host
                .projection()
                .query(&Query::Workspace(WorkspaceQuery::ListProjects(
                    PageRequest {
                        cursor: None,
                        limit
                    }
                )))
                .is_err()
        );
    }
    let QueryReply::Execution(ExecutionReply::Runs(runs)) =
        f.query(Query::Execution(ExecutionQuery::ListRuns(ThreadQuery {
            thread: ThreadId::new("thread-1").unwrap(),
            page: Default::default(),
        })))
    else {
        panic!()
    };
    assert_eq!(runs.items.len(), 1);
    assert_eq!(runs.items[0].role, RunRole::Worker);
    assert!(matches!(
        f.query(Query::Lifecycle(LifecycleQuery::GetCoreStatus)),
        QueryReply::Lifecycle(LifecycleReply::CoreStatus(_))
    ));
}

#[test]
fn committed_bodies_are_lazy_utf8_chunked_and_unavailable_after_deletion() {
    let f = Fixture::new();
    let body = "a😀日本語".repeat(6000);
    let event = Event::new(MessageEvent::MessageCompleted {
        run_id: "run-1".into(),
        text: body.clone(),
    });
    f.store.handle().append_event(None, &event).unwrap();
    let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
        f.query(history(Default::default()))
    else {
        panic!()
    };
    assert_eq!(page.items.len(), 1);
    let MessageContent::Body(reference) = &page.items[0].content else {
        panic!("large text must remain deferred")
    };
    let mut offset = ByteOffset(0);
    let mut joined = String::new();
    loop {
        let QueryReply::Projection(ProjectionReply::Body(chunk)) =
            f.query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
                body_id: reference.body_id.clone(),
                offset,
                max_bytes: 65536,
            })))
        else {
            panic!()
        };
        assert!(chunk.text.len() <= 65536);
        joined.push_str(&chunk.text);
        match chunk.next_offset {
            Some(next) => {
                assert!(next > offset);
                offset = next;
            }
            None => break,
        }
    }
    assert_eq!(joined, body);
    let QueryReply::Projection(ProjectionReply::Body(one)) =
        f.query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: reference.body_id.clone(),
            offset: ByteOffset(1),
            max_bytes: 4,
        })))
    else {
        panic!()
    };
    assert_eq!(one.text, "😀");
    assert_eq!(one.next_offset, Some(ByteOffset(5)));
    let QueryReply::Projection(ProjectionReply::Body(eof)) =
        f.query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: reference.body_id.clone(),
            offset: ByteOffset(body.len() as u64),
            max_bytes: 4,
        })))
    else {
        panic!()
    };
    assert!(eof.text.is_empty());
    assert!(eof.next_offset.is_none());
    let invalid = |offset, bytes| {
        f.host
            .projection()
            .query(&Query::Projection(ProjectionQuery::ReadBody(ReadBody {
                body_id: reference.body_id.clone(),
                offset: ByteOffset(offset),
                max_bytes: bytes,
            })))
    };
    assert!(invalid(2, 65536).is_err()); // inside the first emoji
    assert!(invalid(0, 65537).is_err());
    assert!(invalid(0, 3).is_err());
    f.tombstone();
    assert_eq!(invalid(0, 65536).unwrap_err().code, ErrorCode::NotFound);
    assert!(
        f.host
            .projection()
            .query(&history(Default::default()))
            .is_err()
    );
    let QueryReply::Workspace(WorkspaceReply::Threads(threads)) =
        f.query(Query::Workspace(WorkspaceQuery::ListThreads(ListThreads {
            project: common::project(),
            page: Default::default(),
        })))
    else {
        panic!()
    };
    assert!(threads.items.is_empty());
}

#[test]
fn durable_commits_wake_subscribers_and_use_the_history_index_not_bus_deltas() {
    let f = Fixture::new();
    let mut sub = f.subscribe();
    // A bus-only observation is not yet durable and must not become committed history.
    f.runtime
        .event_bus()
        .emit(Event::new(MessageEvent::MessageDelta {
            run_id: Some("run-1".into()),
            delta: "draft".into(),
        }));
    let event = Event::new(MessageEvent::MessageCompleted {
        run_id: "run-1".into(),
        text: "committed".into(),
    });
    f.store.handle().append_event(None, &event).unwrap();
    let envelope = f.rt.block_on(async {
        loop {
            let envelope = sub.recv().await.unwrap();
            if matches!(
                envelope.event,
                UiEvent::Conversation(ConversationEvent::MessageCommitted { .. })
            ) {
                break envelope;
            }
            assert!(!envelope.event.ends_subscription());
        }
    });
    assert!(envelope.cursor.sequence > sub.started.high_water.sequence);
    let UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) = envelope.event
    else {
        panic!()
    };
    let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
        f.query(history(Default::default()))
    else {
        panic!()
    };
    assert_eq!(page.items, vec![message]);
    let mut replay = f
        .host
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: Some(sub.started.high_water),
        })
        .unwrap();
    assert!(replay.started.snapshot_id.is_none());
    let replayed = f.rt.block_on(async {
        loop {
            let e = replay.recv().await.unwrap();
            if matches!(
                e.event,
                UiEvent::Conversation(ConversationEvent::MessageCommitted { .. })
            ) {
                break e;
            }
        }
    });
    assert_eq!(replayed.cursor, envelope.cursor);
}

#[test]
fn a_bus_burst_preserves_every_committed_message_and_its_replay_index() {
    let f = Fixture::with_runtime_and_bus_capacity(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
        // 73 queued wakeups cross the 64-event batch boundary without overflowing the bus.
        128,
    );
    let mut sub = f.subscribe();
    let after = sub.started.high_water;
    // The projection cannot run until next_message awaits: all commits and wakeups are
    // queued first. Non-durable payloads must not leak into the committed stream.
    let expected = ["first", "second", "third"];
    for (index, text) in expected.iter().enumerate() {
        saved_event(
            &f,
            index as u64 + 1,
            MessageEvent::MessageCompleted {
                run_id: "run-1".into(),
                text: (*text).into(),
            },
        );
        for n in 0..24 {
            f.runtime.event_bus().emit(Event::new(
                event_bus::LifecycleEvent::BackgroundTaskCompleted {
                    task_id: n.to_string(),
                },
            ));
        }
    }
    f.runtime
        .event_bus()
        .emit(Event::new(MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: "not durable".into(),
        }));
    let committed: Vec<_> = expected
        .iter()
        .map(|_| next_message(&f, &mut sub))
        .collect();
    for (index, (message, text)) in committed.iter().zip(expected).enumerate() {
        assert_eq!(message.index, Sequence(index as u64));
        assert_eq!(
            message.content,
            MessageContent::Inline { text: text.into() }
        );
    }
    assert_eq!(messages(&f), committed);
    let mut replay = f
        .host
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: Some(after),
        })
        .unwrap();
    assert!(replay.started.snapshot_id.is_none());
    for message in &committed {
        assert_eq!(&next_message(&f, &mut replay), message);
    }
    for sub in [&mut sub, &mut replay] {
        f.host
            .projection()
            .unsubscribe(&sub.started.subscription_id);
        f.rt.block_on(async {
            loop {
                let event = sub.recv().await.unwrap().event;
                assert!(
                    !matches!(
                        event,
                        UiEvent::Conversation(ConversationEvent::MessageCommitted { .. })
                    ),
                    "no duplicate committed messages"
                );
                if event.ends_subscription() {
                    break;
                }
            }
        });
    }
}

#[test]
fn approval_decision_uses_registry_cas_and_emits_changed_with_ingress_provenance() {
    let mut f = Fixture::new();
    let mut sub = f.subscribe();
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let approval = registry
        .register(
            ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "run-1",
                thread_id: Some("thread-1"),
                tool_name: "shell",
                call_id: "call",
                input: Some(serde_json::json!({"command":"echo hi"})),
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let QueryReply::Approvals(ApprovalsReply::Approvals(page)) =
        f.query(Query::Approvals(ApprovalsQuery::ListApprovals(pending())))
    else {
        panic!()
    };
    let view = &page.items[0];
    assert!(view.summary.len() <= 1024);
    let complete = f
        .host
        .full_approval_input(&view.id, view.core_epoch, view.revision, &common::web())
        .unwrap()
        .unwrap();
    assert_eq!(complete["command"], "echo hi");
    let command = Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
        approval_id: view.id.clone(),
        core_epoch: view.core_epoch,
        approval_revision: view.revision,
        decision: ApprovalDecision::Approve,
    }));
    if let Command::Approvals(ApprovalsCommand::DecideToolApproval(decide)) = &command {
        let mut wrong = decide.clone();
        wrong.core_epoch = InstanceEpoch(wrong.core_epoch.get() + 1);
        assert_eq!(
            f.host
                .handle_command(
                    Command::Approvals(ApprovalsCommand::DecideToolApproval(wrong)),
                    common::web()
                )
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
        let mut stale = decide.clone();
        stale.approval_revision = Revision(stale.approval_revision.get() + 1);
        assert_eq!(
            f.host
                .handle_command(
                    Command::Approvals(ApprovalsCommand::DecideToolApproval(stale)),
                    common::web()
                )
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
    }
    f.host
        .handle_command(command.clone(), common::web())
        .unwrap();
    assert_eq!(
        f.rt.block_on(approval.wait()),
        sandbox::approval::ApprovalOutcome::Approved
    );
    assert_eq!(
        f.host
            .handle_command(command, common::cli())
            .unwrap_err()
            .code,
        ErrorCode::AlreadyResolved
    );
    let changed = f.rt.block_on(async {
        loop {
            let e = sub.recv().await.unwrap();
            if let UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) = e.event
                && approval.state == workbench_protocol::views::ApprovalState::Approved
            {
                break approval;
            }
        }
    });
    assert_eq!(
        changed.decided_by.unwrap().surface,
        workbench_protocol::envelope::Surface::Web
    );
}

#[test]
fn protocol_answer_emits_changed_and_its_receipt_is_hidden_after_requester_deletion() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, store) = common::runtime_with_store(dir.path());
    let question = common::offline_question(&rt, dir.path(), &store);
    store
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread-1".into(),
            project_id: Some(common::project().to_string()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            root_run_id: Some(question.root_run_id.clone()),
            ..Default::default()
        }])
        .unwrap();
    let mut host = common::host_with_project(&rt, runtime, dir.path());
    let QueryReply::Questions(QuestionsReply::Questions(before)) = host
        .projection()
        .query(&Query::Questions(QuestionsQuery::ListQuestions(pending())))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(before.items.len(), 1);
    let mut sub = host
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let session = SessionId::new("answer-session").unwrap();
    let request = RequestId::new("answer-request").unwrap();
    host.handle_request(
        &session,
        &request,
        common::answer_group_command("thread-1", &question, "JSON"),
        common::web(),
    )
    .unwrap();
    let changed = rt.block_on(async {
        loop {
            let e = sub.recv().await.unwrap();
            if let UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) = e.event
                && question
                    .answer
                    .as_ref()
                    .and_then(|a| a.answered_by.as_ref())
                    == Some(&common::web())
            {
                break question;
            }
        }
    });
    assert_eq!(changed.answer.unwrap().text, "JSON");
    assert_eq!(
        host.request_provenance(&session, &request),
        Some(common::web())
    );
    let db = rusqlite::Connection::open(dir.path().join("host.db")).unwrap();
    db.execute(
        "INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES (?1,'thread-1','family')",
        [&question.run_id],
    )
    .unwrap();
    assert!(matches!(
        host.command_receipt(&session, &request).unwrap().state,
        CommandReceiptState::Unknown
    ));
    assert_eq!(host.request_provenance(&session, &request), None);
}

#[test]
fn committed_history_pages_keep_their_high_water_while_new_messages_arrive() {
    let f = Fixture::new();
    for text in ["first", "second", "third"] {
        f.store
            .handle()
            .append_event(
                None,
                &Event::new(MessageEvent::MessageCompleted {
                    run_id: "run-1".into(),
                    text: text.into(),
                }),
            )
            .unwrap();
    }
    let QueryReply::Conversation(ConversationReply::CommittedHistory(first)) =
        f.query(history(PageRequest {
            cursor: None,
            limit: 2,
        }))
    else {
        panic!()
    };
    f.store
        .handle()
        .append_event(
            None,
            &Event::new(MessageEvent::MessageCompleted {
                run_id: "run-1".into(),
                text: "fourth".into(),
            }),
        )
        .unwrap();
    let QueryReply::Conversation(ConversationReply::CommittedHistory(next)) =
        f.query(history(PageRequest {
            cursor: first.next_cursor,
            limit: 2,
        }))
    else {
        panic!()
    };
    assert_eq!(next.snapshot_revision, first.snapshot_revision);
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.items[0].index, Sequence(2));
    assert!(next.next_cursor.is_none());
    assert_eq!(
        next.items[0].content,
        MessageContent::Inline {
            text: "third".into()
        }
    );
}

#[test]
fn legacy_questions_discard_stale_routing_payload_and_preserve_unknown_answer_origin() {
    let f = Fixture::new();
    let mut q = UserQuestion::new_single(
        "q1",
        "run-1",
        "run-1",
        "chat:Worker:thread-1",
        "format?",
        vec!["json".into()],
        true,
    );
    q.responder = Some(event_bus::lane::QuestionResponder::User);
    q.routing_revision = 7;
    q.management_revision = Some(3);
    f.store.handle().create_user_question(&q).unwrap();
    let mut sub = f.subscribe();
    common::answer_directly(&f.runtime, &q, "json").unwrap();
    let answered = f.rt.block_on(async {
        loop {
            let e = sub.recv().await.unwrap();
            if let UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) = e.event
                && question.answer.is_some()
            {
                break question;
            }
        }
    });
    assert_eq!(answered.requester.thread.as_str(), "thread-1");
    assert_eq!(answered.routing_revision, Revision(0));
    assert_eq!(answered.management_revision, Revision(0));
    assert_eq!(answered.answer.unwrap().answered_by, None);
    let QueryReply::Questions(QuestionsReply::Questions(pending)) =
        f.query(Query::Questions(QuestionsQuery::ListQuestions(pending())))
    else {
        panic!()
    };
    assert!(pending.items.is_empty());
}

#[test]
fn a_client_connecting_after_the_update_reads_where_old_pending_questions_are_stuck() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    // Rows an earlier version wrote: no group in the payload. Two wait, two are history.
    for (id, answered, cancelled) in [
        ("question-old-a", 0, 0),
        ("question-old-b", 0, 0),
        ("question-old-answered", 1, 0),
        ("question-old-cancelled", 0, 1),
    ] {
        let payload = serde_json::json!({
            "id": id, "run_id": "run-1", "root_run_id": "run-1",
            "root_name": "chat:Worker:thread-1", "recipient_run_ids": [],
            "title": "old", "options": [], "blocking": true, "answer": null,
            "answer_origin": null, "cancelled": cancelled == 1,
        });
        db.execute(
            "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload,answered,cancelled) VALUES (?1,'run-1','run-1','chat:Worker:thread-1',?2,?3,?4)",
            rusqlite::params![id, payload.to_string(), answered, cancelled],
        )
        .unwrap();
    }
    drop(db);

    let first = legacy_page(&f, None, None, 25);

    // Only the two pending ones are told, with their conversation and count.
    assert!(first.next_cursor.is_none());
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].thread.as_ref().unwrap().as_str(), "thread-1");
    assert_eq!(first.items[0].count, 2);
    assert!(!first.items[0].lane);
}

fn legacy_page(
    f: &Fixture,
    thread: Option<&str>,
    cursor: Option<workbench_protocol::ids::PageCursor>,
    limit: u32,
) -> workbench_protocol::views::Page<workbench_protocol::views::LegacyPendingQuestionsEntry> {
    let QueryReply::Questions(QuestionsReply::LegacyPending(page)) =
        f.query(Query::Questions(QuestionsQuery::GetLegacyPendingQuestions(
            workbench_protocol::namespaces::LegacyPendingQuery {
                thread: thread.map(|id| ThreadId::new(id).unwrap()),
                page: PageRequest { cursor, limit },
            },
        )))
    else {
        panic!()
    };
    page
}

// Given: 70 conversations that each hold one unreadable pending question, and a page of 10
// When: the last conversation is read by its thread, and every page of the whole listing is read
// Then: the last conversation is found with no bound in the way, and the pages hold all 70 once
#[test]
fn old_pending_questions_of_the_seventieth_conversation_are_found_by_thread_and_by_paging() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    for n in 1..=70 {
        let id = format!("question-old-{n}");
        let root = format!("chat:Worker:thread-{n}");
        let payload = serde_json::json!({
            "id": id, "run_id": "run-1", "root_run_id": "run-1",
            "root_name": root, "recipient_run_ids": [],
            "title": "old", "options": [], "blocking": true, "answer": null,
            "answer_origin": null, "cancelled": false,
        });
        db.execute(
            "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload,answered,cancelled) VALUES (?1,'run-1','run-1',?2,?3,0,0)",
            rusqlite::params![id, root, payload.to_string()],
        )
        .unwrap();
    }
    drop(db);

    let last = legacy_page(&f, Some("thread-70"), None, 10);
    assert!(last.next_cursor.is_none());
    assert_eq!(last.items.len(), 1);
    assert_eq!(last.items[0].thread.as_ref().unwrap().as_str(), "thread-70");
    assert_eq!(last.items[0].count, 1);
    assert!(
        legacy_page(&f, Some("thread-71"), None, 10)
            .items
            .is_empty()
    );

    let mut seen = std::collections::BTreeSet::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = legacy_page(&f, None, cursor, 10);
        assert!(page.items.len() <= 10);
        pages += 1;
        for entry in page.items {
            let thread = entry.thread.unwrap().as_str().to_owned();
            assert!(seen.insert(thread.clone()), "{thread} listed twice");
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 7);
    assert_eq!(seen.len(), 70);
    assert!(seen.contains("thread-70"));
}

#[test]
fn snapshot_pages_remain_frozen_and_tombstones_revoke_old_pages_and_replay() {
    log_capture::install();
    let f = Fixture::new();
    for i in 2..=30 {
        f.thread(&format!("thread-{i}"), &format!("run-{i}"), "next");
    }
    let mut sub = f.subscribe();
    let id = sub.started.snapshot_id.clone().unwrap();
    let page = sub.started.initial_page.as_ref().unwrap();
    assert!(page.next_cursor.is_some());
    f.thread("later", "run-later", "not in frozen snapshot");
    let next = f
        .host
        .projection()
        .snapshot_page(
            &id,
            &PageRequest {
                limit: 200,
                cursor: page.next_cursor.clone(),
            },
        )
        .unwrap();
    assert_eq!(next.snapshot_revision, page.snapshot_revision);
    assert!(
        next.items
            .iter()
            .all(|i| !matches!(i, SnapshotItem::Thread(t) if t.id.as_str() == "later"))
    );
    f.tombstone();
    let projection = f.host.projection();
    let epoch = projection.instance_epoch().get();
    assert_eq!(
        projection
            .snapshot_page(&id, &PageRequest::default())
            .unwrap_err()
            .code,
        ErrorCode::ResyncRequired
    );
    assert_eq!(projection.instance_epoch().get(), epoch + 1);
    assert_eq!(
        projection
            .snapshot_page(
                &id,
                &PageRequest {
                    limit: 200,
                    cursor: page.next_cursor.clone(),
                },
            )
            .unwrap_err()
            .code,
        ErrorCode::ResyncRequired,
        "retrying an old page must not re-invalidate the already-revoked snapshot"
    );
    assert_eq!(projection.instance_epoch().get(), epoch + 1);
    let terminal = f.rt.block_on(sub.recv()).unwrap();
    assert!(matches!(
        terminal.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::EpochChanged
        })
    ));
    assert!(f.rt.block_on(sub.recv()).is_none());
    // The one line of the epoch change names what was removed, in counts, and
    // the epoch the subscribers' terminal carries.
    let line = log_capture::the_epoch_change(epoch);
    assert_eq!(line.text("reason"), "Removed");
    assert_eq!(line.number("epoch"), terminal.cursor.core_epoch.get());
    assert_eq!(
        (line.number("threads_gone"), line.number("runs_gone")),
        (1, 1)
    );
    assert_eq!(
        (
            line.number("threads_moved"),
            line.number("questions_gone"),
            line.number("approvals_gone"),
            line.number("receipts_gone"),
            line.number("dropped"),
        ),
        (0, 0, 0, 0, 0)
    );
    assert_eq!(line.text("error_code"), "none");
    let mut resumed = projection
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: Some(sub.started.high_water),
        })
        .unwrap();
    assert_eq!(
        projection.instance_epoch().get(),
        epoch + 1,
        "the immediate resubscription must not repeat the tombstone invalidation"
    );
    assert!(
        resumed
            .started
            .initial_page
            .as_ref()
            .unwrap()
            .items
            .iter()
            .all(|i| !matches!(i, SnapshotItem::Thread(t) if t.id.as_str() == "thread-1"))
    );
    assert!(matches!(
        f.rt.block_on(resumed.recv()).unwrap().event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired { .. })
    ));
}

#[test]
fn lane_questions_use_durable_requester_and_user_or_lead_routing() {
    use storage::{lane_delivery::*, lanes::*};
    let f = Fixture::new();
    f.thread("lead", "lead-root", "lead");
    for (i, policy) in [(1, LanePolicy::Attached), (2, LanePolicy::Detached)] {
        let thread = format!("lane-thread-{i}");
        let run = format!("lane-run-{i}");
        f.thread(&thread, &run, "lane");
        f.store
            .handle()
            .create_lane(NewLane {
                lane_id: format!("lane-{i}"),
                thread_id: thread.clone(),
                origin_thread_id: "lead".into(),
                origin_run_id: "lead-root".into(),
                creation_key: format!("key-{i}"),
                brief: LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "test".into(),
                    inputs: vec![],
                    deliverables: vec![],
                    acceptance_criteria: vec!["routing is visible".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: policy,
                },
                start_seed: "seed".into(),
                project_id: Some(common::project().to_string()),
                project_root: Some(f.dir.path().to_string_lossy().into_owned()),
                title: None,
                at_ns: 1,
            })
            .unwrap();
        let q = UserQuestion::new_single(
            &format!("qlane{i}"),
            &run,
            &run,
            "lane",
            "decide?",
            vec![],
            true,
        );
        f.store
            .handle()
            .create_lane_question(
                format!("lane-{i}"),
                q.clone(),
                QuestionRequester {
                    run_id: run.clone(),
                    root_run_id: run,
                    thread_id: thread,
                },
                LaneDeliveryBinding::Bound,
                2,
            )
            .unwrap();
    }
    let QueryReply::Questions(QuestionsReply::Questions(page)) =
        f.query(Query::Questions(QuestionsQuery::ListQuestions(pending())))
    else {
        panic!()
    };
    // The lead-addressed question is the lead's to decide: no human list shows it before a
    // `route_to_user`. Only the detached lane's question, the user's own, is listed.
    assert_eq!(page.items.len(), 1);
    for q in &page.items {
        assert_eq!(q.routing_revision, Revision(1));
        assert_eq!(q.management_revision, Revision(1));
        assert_eq!(
            q.raised_by,
            workbench_protocol::envelope::Provenance::agent(q.requester.run.clone())
        );
    }
    assert_eq!(page.items[0].requester.thread.as_str(), "lane-thread-2");
    assert_eq!(page.items[0].target, QuestionTarget::User);
    let lead = f
        .host
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::Thread {
                thread: ThreadId::new("lead").unwrap(),
            },
            after: None,
        })
        .unwrap();
    assert!(
        lead.started
            .initial_page
            .unwrap()
            .items
            .iter()
            .all(|i| !matches!(i, SnapshotItem::Question(q) if q.id.as_str() == UserQuestion::id_for("qlane1", 0)))
    );
}

#[test]
fn input_receipt_query_and_changed_event_share_provenance_and_hide_tombstones() {
    let f = Fixture::new();
    let mut sub = f.subscribe();
    f.store
        .handle()
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::User,
                prompt_id: "submission".into(),
                run_id: "run-1".into(),
                root_run_id: "run-1".into(),
                text: "hello".into(),
                status: storage::HostInputStatus::Accepted,
                reason: None,
                accepted_at_ns: 1,
                status_at_ns: 1,
                evidence_id: None,
            },
        )
        .unwrap();
    f.store
        .handle()
        .record_host_chat_submission(
            &storage::HostChatSubmission {
                submission_id: "submission".into(),
                fingerprint: "digest".into(),
                run_id: "run-1".into(),
                provenance_json: serde_json::to_string(&common::web()).unwrap(),
                accepted_at_ns: 1,
            },
            None,
        )
        .unwrap();
    let query = Query::Conversation(ConversationQuery::GetInputReceipts(ThreadQuery {
        thread: ThreadId::new("thread-1").unwrap(),
        page: Default::default(),
    }));
    let QueryReply::Conversation(ConversationReply::InputReceipts(page)) = f.query(query.clone())
    else {
        panic!()
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].sent_by, common::web());
    let changed = f.rt.block_on(async {
        loop {
            if let UiEvent::Conversation(ConversationEvent::InputReceiptChanged { receipt }) =
                sub.recv().await.unwrap().event
            {
                break receipt;
            }
        }
    });
    assert_eq!(changed, page.items[0]);
    f.store
        .handle()
        .mark_host_inputs_unknown("run-1", "ended")
        .unwrap();
    let QueryReply::Conversation(ConversationReply::InputReceipts(next)) = f.query(query.clone())
    else {
        panic!()
    };
    assert_eq!(next.items[0].state, InputReceiptState::Unknown);
    assert_ne!(next.snapshot_revision, page.snapshot_revision);
    let QueryReply::Workspace(WorkspaceReply::Thread(thread)) =
        f.query(Query::Workspace(WorkspaceQuery::GetThread(ThreadTarget {
            thread: ThreadId::new("thread-1").unwrap(),
        })))
    else {
        panic!()
    };
    assert_eq!(thread.root_run.unwrap().as_str(), "run-1");
    f.tombstone();
    let QueryReply::Conversation(ConversationReply::InputReceipts(deleted)) = f.query(query) else {
        panic!()
    };
    assert!(deleted.items.is_empty());
}

fn saved_event(f: &Fixture, at: u64, kind: impl Into<event_bus::EventKind>) -> i64 {
    let mut event = Event::new(kind);
    event.meta.wall_clock = std::time::UNIX_EPOCH + Duration::from_nanos(at);
    f.store.handle().append_event(None, &event).unwrap();
    f.runtime
        .with_storage_reader(|db| db.last_event_id())
        .unwrap()
        .unwrap()
}
fn input(f: &Fixture, id: &str, text: &str, at: i64, status: storage::HostInputStatus) {
    input_for(f, "run-1", id, text, at, status);
}
fn input_for(
    f: &Fixture,
    run: &str,
    id: &str,
    text: &str,
    at: i64,
    status: storage::HostInputStatus,
) {
    receipt(&f.store, run, id, text, at, status);
}
fn receipt(
    store: &storage::Storage,
    run: &str,
    id: &str,
    text: &str,
    at: i64,
    status: storage::HostInputStatus,
) {
    store
        .handle()
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &storage::HostInputReceipt {
                provenance: storage::HostInputProvenance::User,
                prompt_id: id.into(),
                run_id: run.into(),
                root_run_id: run.into(),
                text: text.into(),
                status,
                reason: None,
                accepted_at_ns: at,
                status_at_ns: at,
                evidence_id: None,
            },
        )
        .unwrap();
}
fn messages(f: &Fixture) -> Vec<CommittedMessage> {
    let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
        f.query(history(PageRequest {
            cursor: None,
            limit: 200,
        }))
    else {
        panic!()
    };
    assert!(page.next_cursor.is_none());
    page.items
}
fn next_message(
    f: &Fixture,
    sub: &mut workbench_host::subscriptions::Subscription,
) -> CommittedMessage {
    f.rt.block_on(async {
        loop {
            match sub.recv().await.expect("open subscription").event {
                UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                    break message;
                }
                UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                    panic!("unexpected resync: {reason:?}")
                }
                _ => {}
            }
        }
    })
}
#[test]
fn finish_is_committed_once_and_history_matches_stream_indices() {
    let f = Fixture::new();
    let mut sub = f.subscribe();
    saved_event(
        &f,
        5,
        MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: String::new(),
        },
    );
    saved_event(
        &f,
        10,
        MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: "answer".into(),
        },
    );
    f.host.projection().refresh().unwrap();
    let first = next_message(&f, &mut sub);
    saved_event(
        &f,
        20,
        MessageEvent::FinalResultPublished {
            run_id: "run-1".into(),
            text: "answer".into(),
        },
    );
    saved_event(
        &f,
        30,
        MessageEvent::FinalResultPublished {
            run_id: "run-1".into(),
            text: String::new(),
        },
    );
    saved_event(
        &f,
        40,
        MessageEvent::FinalResultPublished {
            run_id: "run-1".into(),
            text: "finish only".into(),
        },
    );
    f.host.projection().refresh().unwrap();
    let finish = next_message(&f, &mut sub);
    assert_eq!(finish.role, MessageRole::Assistant);
    assert_eq!(finish.index, Sequence(1));
    assert_eq!(
        finish.content,
        MessageContent::Inline {
            text: "finish only".into()
        }
    );
    assert_eq!(messages(&f), vec![first, finish]);
}
#[test]
fn boot_refresh_registers_no_bodies() {
    let large = |text: &str| MessageEvent::MessageCompleted {
        run_id: "run-1".into(),
        text: text.repeat(20 * 1024),
    };
    let f = Fixture::with_history(|store, _| {
        for text in ["a", "b", "c"] {
            store
                .handle()
                .append_event(None, &Event::new(large(text)))
                .unwrap();
        }
    });
    let mut sub = f.subscribe();
    assert_eq!(f.host.projection().retained_bodies(), 0);
    saved_event(&f, 1, large("d"));
    f.host.projection().refresh().unwrap();
    let message = next_message(&f, &mut sub);
    assert_eq!(message.index, Sequence(3));
    assert!(matches!(message.content, MessageContent::Body(_)));
    assert_eq!(f.host.projection().retained_bodies(), 1);
}
#[test]
fn delivered_followups_merge_by_acceptance_order_and_deduplicate_initial_prompt() {
    let f = Fixture::new();
    let mut sub = f.subscribe();
    input(
        &f,
        "initial",
        "hello",
        10,
        storage::HostInputStatus::Delivered,
    );
    saved_event(
        &f,
        20,
        event_bus::LifecycleEvent::TaskPromptPublished {
            run_id: "run-1".into(),
            agent_name: "Worker".into(),
            role: "Worker".into(),
            parent_run_id: None,
            prompt: "expanded".into(),
            user_text: Some("hello".into()),
            skills: vec![],
        },
    );
    saved_event(
        &f,
        30,
        MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: "first answer".into(),
        },
    );
    f.host.projection().refresh().unwrap();
    let first = next_message(&f, &mut sub);
    let answer = next_message(&f, &mut sub);
    input(
        &f,
        "second",
        "followup",
        40,
        storage::HostInputStatus::Delivered,
    );
    input(
        &f,
        "third",
        "hello",
        50,
        storage::HostInputStatus::Delivered,
    );
    for (id, status) in [
        ("pending", storage::HostInputStatus::Accepted),
        ("cancelled", storage::HostInputStatus::Withdrawn),
        ("dropped", storage::HostInputStatus::Dropped),
        ("unknown", storage::HostInputStatus::Unknown),
    ] {
        input(&f, id, id, 60, status);
    }
    // A durable Delivered receipt is enough, even without a saved bus notification.
    // The body-free notification wakes projection; its payload is not the body.
    f.runtime
        .event_bus()
        .emit(Event::new(event_bus::LifecycleEvent::HostInputDelivered {
            run_id: "run-1".into(),
            prompt_id: "second".into(),
        }));
    let second = next_message(&f, &mut sub);
    let third = next_message(&f, &mut sub);
    assert_eq!(
        [first.index, answer.index, second.index, third.index],
        [Sequence(0), Sequence(1), Sequence(2), Sequence(3)]
    );
    assert_eq!(
        second.content,
        MessageContent::Inline {
            text: "followup".into()
        }
    );
    assert_eq!(
        third.content,
        MessageContent::Inline {
            text: "hello".into()
        }
    );
    assert_eq!(messages(&f), vec![first, answer, second, third]);
}
fn deliver(f: &Fixture, prompt: &str) {
    f.store
        .handle()
        .transition_host_inputs(&[storage::HostInputTransition {
            prompt_id: prompt.into(),
            status: storage::HostInputStatus::Delivered,
            reason: None,
        }])
        .unwrap();
}
/// The events of the next pass up to the first committed message of `until`, which is returned
/// with the events before it. A resync fails the test: the subscription must go on.
fn events_until_message(
    f: &Fixture,
    sub: &mut workbench_host::subscriptions::Subscription,
    until: &str,
) -> (Vec<UiEvent>, CommittedMessage) {
    let id = sub.started.subscription_id.clone();
    let epoch = sub.started.high_water.core_epoch;
    let mut before = Vec::new();
    f.rt.block_on(async {
        loop {
            let e = sub.recv().await.expect("the subscription stays open");
            assert_eq!((&e.subscription_id, e.cursor.core_epoch), (&id, epoch));
            match e.event {
                UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                    panic!("unexpected resync: {reason:?}")
                }
                UiEvent::Conversation(ConversationEvent::MessageCommitted { message })
                    if message.run.as_str() == until =>
                {
                    break (before, message);
                }
                event @ UiEvent::Conversation(
                    ConversationEvent::MessageCommitted { .. }
                    | ConversationEvent::HistoryInvalidated { .. },
                ) => before.push(event),
                _ => {}
            }
        }
    })
}
fn invalidated(thread: &str) -> UiEvent {
    UiEvent::Conversation(ConversationEvent::HistoryInvalidated {
        thread: ThreadId::new(thread).unwrap(),
    })
}
fn expect_invalidated(
    f: &Fixture,
    sub: &mut workbench_host::subscriptions::Subscription,
    thread: &str,
) {
    let (id, epoch) = (
        sub.started.subscription_id.clone(),
        sub.started.high_water.core_epoch,
    );
    let e = f.rt.block_on(async {
        loop {
            let e = sub.recv().await.expect("the subscription stays open");
            match e.event {
                UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                    panic!("unexpected resync: {reason:?}")
                }
                UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                    panic!("unexpected message {message:?}")
                }
                UiEvent::Conversation(ConversationEvent::HistoryInvalidated { .. }) => break e,
                _ => {}
            }
        }
    });
    assert_eq!((&e.subscription_id, e.cursor.core_epoch), (&id, epoch));
    assert_eq!(e.event, invalidated(thread));
}
#[test]
fn late_delivery_invalidates_one_thread_and_keeps_the_subscription() {
    let f = current_thread_fixture();
    f.thread("thread-2", "run-2", "Second");
    input(
        &f,
        "late",
        "followup",
        10,
        storage::HostInputStatus::Accepted,
    );
    let mut sub = f.subscribe();
    saved_event(&f, 20, answer("run-1", "answer"));
    f.host.projection().refresh().unwrap();
    // The row reaches the client over the subscription it keeps, before the delivery.
    let first = next_message(&f, &mut sub);
    assert_eq!((first.index, inline(&first)), (Sequence(0), "answer"));
    deliver(&f, "late");
    // Another thread's row of the same pass follows the notice and is not lost.
    saved_event(&f, 30, answer("run-2", "elsewhere"));
    f.host.projection().refresh().unwrap();
    let (before, elsewhere) = events_until_message(&f, &mut sub, "run-2");
    assert_eq!(before, [invalidated("thread-1")]);
    assert_eq!(
        (elsewhere.index, inline(&elsewhere)),
        (Sequence(0), "elsewhere")
    );
    let history = messages(&f);
    let run_1: Vec<_> = history
        .iter()
        .filter(|m| m.run.as_str() == "run-1")
        .map(|m| (m.index, m.role, inline(m).to_owned()))
        .collect();
    assert_eq!(
        run_1,
        [
            (Sequence(0), MessageRole::User, "followup".to_owned()),
            (Sequence(1), MessageRole::Assistant, "answer".to_owned()),
        ]
    );
    // The stream goes on in the new numbering, without resending the shifted row.
    saved_event(&f, 40, answer("run-1", "later"));
    f.host.projection().refresh().unwrap();
    let later = next_message(&f, &mut sub);
    assert_eq!((later.index, inline(&later)), (Sequence(2), "later"));
}
#[test]
fn rows_committed_in_the_invalidating_pass_follow_the_notice_once() {
    let f = current_thread_fixture();
    input(
        &f,
        "late",
        "followup",
        10,
        storage::HostInputStatus::Accepted,
    );
    let mut sub = f.subscribe();
    saved_event(&f, 20, answer("run-1", "answer"));
    // Two inputs no committed row has reached yet are published after the answer.
    for (id, at) in [("t1", 100), ("t2", 110)] {
        input(&f, id, id, at, storage::HostInputStatus::Delivered);
    }
    f.host.projection().refresh().unwrap();
    for expected in ["answer", "t1", "t2"] {
        assert_eq!(inline(&next_message(&f, &mut sub)), expected);
    }
    deliver(&f, "late");
    // Its index, 2, is below the published count of 3: the index cannot tell it from the
    // shifted rows, the id of the row that emitted it can.
    saved_event(&f, 30, answer("run-1", "new"));
    f.host.projection().refresh().unwrap();
    let (before, new) = events_until_message(&f, &mut sub, "run-1");
    assert_eq!(before, [invalidated("thread-1")]);
    assert_eq!((new.index, inline(&new)), (Sequence(2), "new"));
    let texts: Vec<_> = messages(&f).iter().map(|m| inline(m).to_owned()).collect();
    assert_eq!(texts, ["followup", "answer", "new", "t1", "t2"]);
    saved_event(&f, 150, answer("run-1", "later"));
    f.host.projection().refresh().unwrap();
    let later = next_message(&f, &mut sub);
    assert_eq!((later.index, inline(&later)), (Sequence(5), "later"));
}
#[test]
fn skewed_cross_run_clocks_keep_history_and_stream_indices_equal() {
    let f = current_thread_fixture();
    f.thread("thread-2", "run-2", "Second");
    let mut sub = f.subscribe();
    let answer = |run: &str, text: &str| MessageEvent::MessageCompleted {
        run_id: run.into(),
        text: text.into(),
    };
    // run-2's clock runs ahead: it must not pull run-1's input before run-1's own rows.
    saved_event(&f, 200, answer("run-2", "elsewhere"));
    saved_event(&f, 50, answer("run-1", "before"));
    input(
        &f,
        "followup",
        "followup",
        100,
        storage::HostInputStatus::Delivered,
    );
    saved_event(&f, 150, answer("run-1", "after"));
    f.host.projection().refresh().unwrap();
    let mut streamed: Vec<_> = (0..4).map(|_| next_message(&f, &mut sub)).collect();
    streamed.retain(|m| m.run.as_str() == "run-1");
    let texts: Vec<_> = streamed
        .iter()
        .map(|m| match &m.content {
            MessageContent::Inline { text } => text.as_str(),
            other => panic!("unexpected content {other:?}"),
        })
        .collect();
    assert_eq!(texts, ["before", "followup", "after"]);
    assert_eq!(messages(&f), streamed);
}
fn current_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
fn row_meter(f: &Fixture) -> std::sync::Arc<storage::test_support::EventRowMeter> {
    f.runtime
        .with_storage_reader(|db| Ok(storage::test_support::meter_event_rows(db)))
        .unwrap()
        .unwrap()
}
fn stamped(at: u64, kind: impl Into<event_bus::EventKind>) -> Event {
    let mut event = Event::new(kind);
    event.meta.wall_clock = std::time::UNIX_EPOCH + Duration::from_nanos(at);
    event
}
fn answer(run: &str, text: &str) -> MessageEvent {
    MessageEvent::MessageCompleted {
        run_id: run.into(),
        text: text.into(),
    }
}
fn inline(message: &CommittedMessage) -> &str {
    match &message.content {
        MessageContent::Inline { text } => text,
        other => panic!("unexpected content {other:?}"),
    }
}
fn expect_resync(f: &Fixture, sub: &mut workbench_host::subscriptions::Subscription) {
    f.rt.block_on(async {
        loop {
            match sub.recv().await.expect("open subscription").event {
                UiEvent::Projection(ProjectionEvent::ResyncRequired { .. }) => break,
                UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                    panic!("unexpected message {message:?}")
                }
                _ => {}
            }
        }
    });
    assert!(f.rt.block_on(sub.recv()).is_none());
}
#[test]
fn refresh_cost_does_not_scale_with_old_history() {
    for n in [20, 400] {
        let f = Fixture::with_history_on(current_thread(), |store, root| {
            for run in 2..=4 {
                seed_thread(
                    store,
                    root,
                    &format!("thread-{run}"),
                    &format!("run-{run}"),
                    "next",
                );
            }
            for i in 0..n {
                for run in 1..=4 {
                    let event = stamped(i, answer(&format!("run-{run}"), &format!("{run}:{i}")));
                    store.handle().append_event(None, &event).unwrap();
                }
            }
        });
        let mut sub = f.subscribe();
        let rows = row_meter(&f);
        let bodies = read_meter(&f);
        saved_event(&f, n, answer("run-1", "hydrates"));
        f.host.projection().refresh().unwrap();
        assert_eq!(next_message(&f, &mut sub).index, Sequence(n));
        assert_eq!(rows.counts().rows_fetched, n + 1);
        saved_event(&f, n + 1, answer("run-1", "appended"));
        f.host.projection().refresh().unwrap();
        let message = next_message(&f, &mut sub);
        assert_eq!(message.index, Sequence(n + 1));
        assert_eq!(inline(&message), "appended");
        assert_eq!(
            rows.counts().rows_fetched,
            n + 2,
            "history of {n} messages per run"
        );
        assert_eq!(
            bodies.counts(),
            storage::test_support::BodyReadCounts::default()
        );
    }
}
#[test]
fn tail_rowid_reuse_is_published_once() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    saved_event(&f, 10, answer("run-1", "zero"));
    f.host.projection().refresh().unwrap();
    assert_eq!(next_message(&f, &mut sub).index, Sequence(0));
    let tail = saved_event(
        &f,
        20,
        MessageEvent::StreamRetried {
            run_id: Some("run-1".into()),
        },
    );
    f.host.projection().refresh().unwrap();
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    db.execute("DELETE FROM events WHERE id=?1", [tail])
        .unwrap();
    assert_eq!(saved_event(&f, 30, answer("run-1", "one")), tail);
    f.host.projection().refresh().unwrap();
    let reused = next_message(&f, &mut sub);
    assert_eq!((reused.index, inline(&reused)), (Sequence(1), "one"));
    f.host.projection().refresh().unwrap();
    saved_event(&f, 40, answer("run-1", "two"));
    f.host.projection().refresh().unwrap();
    let next = next_message(&f, &mut sub);
    assert_eq!((next.index, inline(&next)), (Sequence(2), "two"));
    assert_eq!(messages(&f).len(), 3);
}
#[test]
fn deleting_all_anchors_recuts_with_resync() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    let mut anchors = Vec::new();
    for (at, text) in [(10, "zero"), (20, "one")] {
        anchors.push(saved_event(&f, at, answer("run-1", text)));
        f.host.projection().refresh().unwrap();
        next_message(&f, &mut sub);
    }
    let kept = saved_event(
        &f,
        30,
        event_bus::LifecycleEvent::TaskPromptPublished {
            run_id: "run-2".into(),
            agent_name: "Worker".into(),
            role: "Worker".into(),
            parent_run_id: None,
            prompt: "elsewhere".into(),
            user_text: None,
            skills: vec![],
        },
    );
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    for id in &anchors {
        db.execute("DELETE FROM events WHERE id=?1", [id]).unwrap();
    }
    f.host.projection().refresh().unwrap();
    expect_resync(&f, &mut sub);
    assert!(messages(&f).is_empty());
    let mut sub = f.subscribe();
    assert!(saved_event(&f, 40, answer("run-1", "after")) > kept);
    f.host.projection().refresh().unwrap();
    let after = next_message(&f, &mut sub);
    assert_eq!((after.index, inline(&after)), (Sequence(0), "after"));
}
#[test]
fn deleted_newest_anchor_falls_back_without_republishing() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    saved_event(&f, 10, answer("run-1", "zero"));
    f.host.projection().refresh().unwrap();
    next_message(&f, &mut sub);
    saved_event(&f, 20, answer("run-1", "one"));
    saved_event(&f, 30, answer("run-1", "two"));
    // Like a reclaimed run's rows, the newest anchor goes and its id is reused.
    let newest = saved_event(&f, 35, answer("run-9", "reclaimed"));
    f.host.projection().refresh().unwrap();
    for _ in 0..2 {
        next_message(&f, &mut sub);
    }
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    db.execute("DELETE FROM events WHERE id=?1", [newest])
        .unwrap();
    assert_eq!(saved_event(&f, 40, answer("run-1", "three")), newest);
    f.host.projection().refresh().unwrap();
    let next = next_message(&f, &mut sub);
    assert_eq!((next.index, inline(&next)), (Sequence(3), "three"));
}
#[test]
fn late_delivery_rebuilds_only_that_run() {
    let f = Fixture::with_history_on(current_thread(), |store, root| {
        seed_thread(store, root, "thread-2", "run-2", "Second");
        for i in 0..50 {
            let event = stamped(i, answer("run-2", &format!("other {i}")));
            store.handle().append_event(None, &event).unwrap();
        }
    });
    let mut sub = f.subscribe();
    input(
        &f,
        "late",
        "followup",
        100,
        storage::HostInputStatus::Accepted,
    );
    for (at, text) in [(90, "before"), (110, "answer"), (120, "more")] {
        saved_event(&f, at, answer("run-1", text));
    }
    f.host.projection().refresh().unwrap();
    for _ in 0..3 {
        next_message(&f, &mut sub);
    }
    let rows = row_meter(&f);
    f.store
        .handle()
        .transition_host_inputs(&[storage::HostInputTransition {
            prompt_id: "late".into(),
            status: storage::HostInputStatus::Delivered,
            reason: None,
        }])
        .unwrap();
    f.host.projection().refresh().unwrap();
    expect_invalidated(&f, &mut sub, "thread-1");
    assert_eq!(rows.counts().rows_fetched, 3);
    let history: Vec<_> = messages(&f)
        .into_iter()
        .filter(|m| m.run.as_str() == "run-1")
        .collect();
    let texts: Vec<_> = history.iter().map(inline).collect();
    assert_eq!(texts, ["before", "followup", "answer", "more"]);
}
fn trailing_input_then(at: u64) -> (Fixture, Option<CommittedMessage>) {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    saved_event(&f, 10, answer("run-1", "answer"));
    f.host.projection().refresh().unwrap();
    assert_eq!(next_message(&f, &mut sub).index, Sequence(0));
    input(
        &f,
        "followup",
        "followup",
        100,
        storage::HostInputStatus::Delivered,
    );
    f.host.projection().refresh().unwrap();
    let trailing = next_message(&f, &mut sub);
    assert_eq!(
        (trailing.index, inline(&trailing)),
        (Sequence(1), "followup")
    );
    saved_event(&f, at, answer("run-1", "event"));
    f.host.projection().refresh().unwrap();
    if at < 100 {
        expect_resync(&f, &mut sub);
        return (f, None);
    }
    let next = next_message(&f, &mut sub);
    (f, Some(next))
}
#[test]
fn trailing_input_then_earlier_event_resyncs() {
    let (f, appended) = trailing_input_then(50);
    assert!(appended.is_none());
    let texts: Vec<_> = messages(&f).iter().map(|m| inline(m).to_owned()).collect();
    assert_eq!(texts, ["answer", "event", "followup"]);
}
#[test]
fn trailing_input_then_later_event_appends() {
    let (f, appended) = trailing_input_then(150);
    let appended = appended.unwrap();
    assert_eq!((appended.index, inline(&appended)), (Sequence(2), "event"));
    let texts: Vec<_> = messages(&f).iter().map(|m| inline(m).to_owned()).collect();
    assert_eq!(texts, ["answer", "followup", "event"]);
}
// Display order around running tool calls (#2089). Every clock is explicit.
fn call_started(f: &Fixture, at: u64, call: &str) -> i64 {
    saved_event(
        f,
        at,
        event_bus::ToolEvent::ToolStarted {
            tool_name: "shell".into(),
            call_id: call.into(),
            input: None,
            run_id: Some("run-1".into()),
            parent_call_id: None,
        },
    )
}
fn call_completed(f: &Fixture, at: u64, call: &str) -> i64 {
    saved_event(
        f,
        at,
        event_bus::ToolEvent::ToolCompleted {
            tool_name: "shell".into(),
            call_id: call.into(),
            is_error: false,
            output: Some("out".into()),
            detail: None,
            run_id: Some("run-1".into()),
            parent_call_id: None,
        },
    )
}
fn said(f: &Fixture, at: u64, text: &str) -> i64 {
    saved_event(f, at, answer("run-1", text))
}
/// A committed row by its number and its call id or text.
fn labelled(message: &CommittedMessage) -> String {
    let label = message
        .tool
        .as_ref()
        .map_or_else(|| inline(message), |tool| tool.call_id.as_str());
    format!("{}:{label}", message.index.get())
}
fn read_labels(f: &Fixture) -> Vec<String> {
    messages(f).iter().map(labelled).collect()
}
/// The rows and history notices a subscription holds now. Publication is synchronous, so
/// what the last refresh sent is already queued and this does not wait.
fn told(sub: &mut workbench_host::subscriptions::Subscription) -> Vec<String> {
    use std::future::Future;
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut told = Vec::new();
    while let std::task::Poll::Ready(Some(event)) = std::pin::pin!(sub.recv()).poll(&mut cx) {
        match event.event {
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) => {
                told.push(labelled(&message));
            }
            UiEvent::Conversation(ConversationEvent::HistoryInvalidated { thread }) => {
                assert_eq!(thread.as_str(), "thread-1");
                told.push("invalidated".into());
            }
            UiEvent::Projection(ProjectionEvent::ResyncRequired { .. }) => {
                told.push("resync".into());
            }
            _ => {}
        }
    }
    told
}
fn refreshed(f: &Fixture, sub: &mut workbench_host::subscriptions::Subscription) -> Vec<String> {
    f.host.projection().refresh().unwrap();
    told(sub)
}
/// The same store served by a new host, whose scanner knows no run yet.
fn restarted(f: Fixture) -> Fixture {
    let Fixture {
        rt,
        dir,
        store,
        runtime,
        host,
    } = f;
    drop((host, runtime, store));
    let (runtime, store) = common::runtime_with_store_and_bus_capacity(dir.path(), 64);
    let host = common::host_with_project(&rt, runtime.clone(), dir.path());
    Fixture {
        rt,
        dir,
        store,
        runtime,
        host,
    }
}
fn delivered(f: &Fixture, id: &str, at: i64) {
    input(f, id, id, at, storage::HostInputStatus::Delivered);
}
// L1
#[test]
fn an_input_delivered_after_its_call_is_appended_behind_it() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    said(&f, 5, "answer");
    assert_eq!(refreshed(&f, &mut sub), ["0:answer"]);
    call_started(&f, 10, "A");
    input(&f, "in", "in", 15, storage::HostInputStatus::Accepted);
    call_completed(&f, 20, "A");
    assert_eq!(refreshed(&f, &mut sub), ["1:A"]);
    deliver(&f, "in");
    assert_eq!(refreshed(&f, &mut sub), ["2:in"]);
    assert!(refreshed(&f, &mut sub).is_empty());
    assert_eq!(read_labels(&f), ["0:answer", "1:A", "2:in"]);
}
// L1b
#[test]
fn an_input_delivered_after_later_rows_invalidates_its_thread_once() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    call_started(&f, 10, "A");
    input(&f, "in", "in", 15, storage::HostInputStatus::Accepted);
    call_completed(&f, 20, "A");
    said(&f, 30, "response");
    assert_eq!(refreshed(&f, &mut sub), ["0:A", "1:response"]);
    deliver(&f, "in");
    assert_eq!(refreshed(&f, &mut sub), ["invalidated"]);
    assert!(refreshed(&f, &mut sub).is_empty());
    assert_eq!(read_labels(&f), ["0:A", "1:in", "2:response"]);
}
// L2
#[test]
fn an_input_published_while_its_call_runs_moves_behind_it_with_one_notice() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    said(&f, 5, "answer");
    call_started(&f, 10, "A");
    delivered(&f, "in", 15);
    assert_eq!(refreshed(&f, &mut sub), ["0:answer", "1:in"]);
    call_completed(&f, 20, "A");
    // The completion follows the notice, as every row committed in that pass does.
    assert_eq!(refreshed(&f, &mut sub), ["invalidated", "1:A"]);
    assert!(refreshed(&f, &mut sub).is_empty());
    assert_eq!(read_labels(&f), ["0:answer", "1:A", "2:in"]);
}
// L4
#[test]
fn a_restart_while_an_input_waits_keeps_stream_and_read_numbers_equal() {
    let f = current_thread_fixture();
    call_started(&f, 10, "A");
    delivered(&f, "in", 15);
    let f = restarted(f);
    let mut sub = f.subscribe();
    assert!(refreshed(&f, &mut sub).is_empty());
    assert_eq!(read_labels(&f), ["0:in"]);
    call_completed(&f, 20, "A");
    assert_eq!(refreshed(&f, &mut sub), ["invalidated", "0:A"]);
    assert_eq!(read_labels(&f), ["0:A", "1:in"]);
    let Query::Conversation(ConversationQuery::ReadCommittedHistory(mut latest)) =
        history(PageRequest {
            cursor: None,
            limit: 1,
        })
    else {
        panic!()
    };
    latest.direction = HistoryDirection::Backward;
    let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) = f.query(
        Query::Conversation(ConversationQuery::ReadCommittedHistory(latest)),
    ) else {
        panic!()
    };
    assert_eq!(
        page.items.iter().map(labelled).collect::<Vec<_>>(),
        ["1:in"]
    );
    assert!(refreshed(&f, &mut sub).is_empty());
}
// L5
#[test]
fn a_call_that_never_completes_leaves_the_input_until_the_next_response() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    call_started(&f, 10, "orphan");
    call_started(&f, 11, "B");
    delivered(&f, "in", 15);
    call_completed(&f, 20, "B");
    assert_eq!(refreshed(&f, &mut sub), ["0:in", "1:B"]);
    assert!(refreshed(&f, &mut sub).is_empty());
    said(&f, 30, "response");
    assert_eq!(refreshed(&f, &mut sub), ["invalidated", "2:response"]);
    assert!(refreshed(&f, &mut sub).is_empty());
    assert_eq!(read_labels(&f), ["0:B", "1:in", "2:response"]);
}
// L6 and, restarted, L6c: the rows of a call are saved after its delivery was published.
#[test]
fn a_call_saved_after_the_published_delivery_resyncs_once() {
    for restart in [false, true] {
        let mut f = current_thread_fixture();
        let mut sub = f.subscribe();
        said(&f, 5, "answer");
        assert_eq!(refreshed(&f, &mut sub), ["0:answer"]);
        delivered(&f, "in", 15);
        assert_eq!(refreshed(&f, &mut sub), ["1:in"]);
        if restart {
            drop(sub);
            f = restarted(f);
            sub = f.subscribe();
            assert!(refreshed(&f, &mut sub).is_empty());
        }
        call_started(&f, 10, "A");
        call_completed(&f, 20, "A");
        assert_eq!(refreshed(&f, &mut sub), ["resync"], "restart={restart}");
        let mut sub = f.subscribe();
        assert_eq!(read_labels(&f), ["0:answer", "1:A", "2:in"]);
        assert!(refreshed(&f, &mut sub).is_empty());
    }
}
// L7 and, restarted, L7c: parallel completions become visible in separate passes.
#[test]
fn parallel_completions_seen_apart_move_the_input_once_each() {
    for restart in [false, true] {
        let mut f = current_thread_fixture();
        let mut sub = f.subscribe();
        call_started(&f, 10, "A");
        call_started(&f, 11, "C");
        delivered(&f, "in", 15);
        assert_eq!(refreshed(&f, &mut sub), ["0:in"]);
        if restart {
            drop(sub);
            f = restarted(f);
            sub = f.subscribe();
            assert!(refreshed(&f, &mut sub).is_empty());
        }
        // Stamped before the acceptance, so the input is not merged yet.
        call_completed(&f, 12, "A");
        assert_eq!(
            refreshed(&f, &mut sub),
            ["invalidated", "0:A"],
            "restart={restart}"
        );
        call_completed(&f, 20, "C");
        assert_eq!(
            refreshed(&f, &mut sub),
            ["invalidated", "1:C"],
            "restart={restart}"
        );
        assert!(refreshed(&f, &mut sub).is_empty());
        assert_eq!(read_labels(&f), ["0:A", "1:C", "2:in"]);
    }
}
// L8
#[test]
fn a_later_call_does_not_delay_the_input_in_the_stream() {
    let f = current_thread_fixture();
    let mut sub = f.subscribe();
    said(&f, 5, "answer");
    assert_eq!(refreshed(&f, &mut sub), ["0:answer"]);
    call_started(&f, 10, "A");
    delivered(&f, "in", 15);
    call_started(&f, 16, "B");
    call_completed(&f, 20, "A");
    assert_eq!(refreshed(&f, &mut sub), ["1:A", "2:in"]);
    assert!(refreshed(&f, &mut sub).is_empty());
    call_completed(&f, 25, "B");
    assert_eq!(refreshed(&f, &mut sub), ["3:B"]);
}
fn break_payload(f: &Fixture, id: i64) {
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    db.execute(
        "UPDATE events SET payload='{\"kind\":\"Removed\"}' WHERE id=?1",
        [id],
    )
    .unwrap();
}
// U1
#[test]
fn an_unreadable_tool_start_leaves_the_input_where_it_was_accepted() {
    for accepted in [8, 15] {
        let f = current_thread_fixture();
        let mut sub = f.subscribe();
        said(&f, 5, "answer");
        assert_eq!(refreshed(&f, &mut sub), ["0:answer"]);
        let start = call_started(&f, 10, "A");
        delivered(&f, "in", accepted);
        call_completed(&f, 20, "A");
        break_payload(&f, start);
        assert_eq!(refreshed(&f, &mut sub), ["1:in", "2:A"], "{accepted}");
        assert_eq!(read_labels(&f), ["0:answer", "1:in", "2:A"]);
        assert_eq!(
            f.host.projection().history_route(),
            Some(workbench_host::queries::HistoryRoute::Legacy("dirty"))
        );
    }
}
// U2
#[test]
fn other_unreadable_tool_rows_isolate_their_run() {
    // A completion, and a start whose columns are unusable.
    for completion in [true, false] {
        let f = current_thread_fixture();
        let mut sub = f.subscribe();
        said(&f, 5, "answer");
        assert_eq!(refreshed(&f, &mut sub), ["0:answer"]);
        let start = call_started(&f, 10, "A");
        let done = call_completed(&f, 20, "A");
        if completion {
            break_payload(&f, done);
        } else {
            let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
            db.execute("UPDATE events SET monotonic_ns='x' WHERE id=?1", [start])
                .unwrap();
        }
        // Unlike an unreadable start, these are not folded as if the call were unknown.
        assert_eq!(
            refreshed(&f, &mut sub),
            ["invalidated"],
            "completion={completion}"
        );
        assert!(refreshed(&f, &mut sub).is_empty());
    }
}
#[test]
fn new_run_after_cut_publishes_from_zero() {
    let f = current_thread_fixture();
    saved_event(&f, 10, answer("run-2", "early"));
    saved_event(&f, 20, answer("run-1", "first"));
    let mut sub = f.subscribe();
    saved_event(&f, 30, answer("run-1", "second"));
    f.host.projection().refresh().unwrap();
    assert_eq!(next_message(&f, &mut sub).index, Sequence(1));
    f.thread("thread-2", "run-2", "Second");
    saved_event(&f, 40, answer("run-2", "late"));
    f.host.projection().refresh().unwrap();
    let joined: Vec<_> = (0..2).map(|_| next_message(&f, &mut sub)).collect();
    let joined: Vec<_> = joined
        .iter()
        .map(|m| (m.run.as_str(), m.index, inline(m)))
        .collect();
    assert_eq!(
        joined,
        [
            ("run-2", Sequence(0), "early"),
            ("run-2", Sequence(1), "late")
        ]
    );
}
#[test]
fn unreadable_committed_row_isolates_its_run_only() {
    let f = current_thread_fixture();
    f.thread("thread-2", "run-2", "Second");
    let mut sub = f.subscribe();
    saved_event(&f, 10, answer("run-1", "zero"));
    f.host.projection().refresh().unwrap();
    assert_eq!(next_message(&f, &mut sub).index, Sequence(0));
    let broken = saved_event(&f, 20, answer("run-1", "one"));
    let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
    let payload: rusqlite::types::Value = db
        .query_row("SELECT payload FROM events WHERE id=?1", [broken], |r| {
            r.get(0)
        })
        .unwrap();
    db.execute(
        "UPDATE events SET payload='{\"kind\":\"Removed\"}' WHERE id=?1",
        [broken],
    )
    .unwrap();
    saved_event(&f, 30, answer("run-2", "other"));
    // The same subscription is told to reread the one thread, and the other run goes on.
    f.host.projection().refresh().unwrap();
    expect_invalidated(&f, &mut sub, "thread-1");
    assert_eq!(inline(&next_message(&f, &mut sub)), "other");
    let reread = f.host.handle_query(
        &SessionId::new("session").unwrap(),
        &history(PageRequest {
            cursor: None,
            limit: 200,
        }),
        &workbench_host::provenance::local_desktop(),
    );
    assert!(reread.is_err());

    // A repair is visible to a history read, not to the running scanner.
    db.execute(
        "UPDATE events SET payload=?1 WHERE id=?2",
        rusqlite::params![payload, broken],
    )
    .unwrap();
    saved_event(&f, 40, answer("run-1", "two"));
    saved_event(&f, 50, answer("run-2", "more"));
    f.host.projection().refresh().unwrap();
    assert_eq!(inline(&next_message(&f, &mut sub)), "more");
    let texts: Vec<_> = messages(&f).iter().map(|m| inline(m).to_owned()).collect();
    assert_eq!(texts, ["zero", "one", "two"]);
}
#[test]
fn boot_reads_no_event_rows() {
    let rt = current_thread();
    let dir = tempfile::tempdir().unwrap();
    let (runtime, store) = common::runtime_with_store_and_bus_capacity(dir.path(), 64);
    seed_thread(&store, dir.path(), "thread-1", "run-1", "First");
    seed_thread(&store, dir.path(), "thread-2", "run-2", "Second");
    for i in 0..50 {
        for run in ["run-1", "run-2"] {
            let event = stamped(i * 10, answer(run, &format!("{run}:{i}")));
            store.handle().append_event(None, &event).unwrap();
        }
    }
    receipt(
        &store,
        "run-1",
        "followup",
        "followup",
        1_000,
        storage::HostInputStatus::Delivered,
    );
    let rows = runtime
        .with_storage_reader(|db| Ok(storage::test_support::meter_event_rows(db)))
        .unwrap()
        .unwrap();
    let host = common::host_with_project(&rt, runtime.clone(), dir.path());
    let f = Fixture {
        rt,
        dir,
        store,
        runtime,
        host,
    };
    let mut sub = f.subscribe();
    f.host.projection().refresh().unwrap();
    assert_eq!(rows.counts().rows_fetched, 0);
    saved_event(&f, 2_000, answer("run-2", "after"));
    f.host.projection().refresh().unwrap();
    let after = next_message(&f, &mut sub);
    assert_eq!((after.run.as_str(), after.index), ("run-2", Sequence(50)));
}
#[test]
fn cold_run_first_message_after_boot_has_index_equal_to_precut_count() {
    let f = Fixture::with_history_on(current_thread(), |store, _| {
        for (at, text) in [(10, "zero"), (20, "one"), (30, "answer")] {
            let event = stamped(at, answer("run-1", text));
            store.handle().append_event(None, &event).unwrap();
        }
        receipt(
            store,
            "run-1",
            "followup",
            "followup",
            40,
            storage::HostInputStatus::Delivered,
        );
    });
    let mut sub = f.subscribe();
    saved_event(
        &f,
        50,
        MessageEvent::FinalResultPublished {
            run_id: "run-1".into(),
            text: "answer".into(),
        },
    );
    saved_event(&f, 60, answer("run-1", "after"));
    f.host.projection().refresh().unwrap();
    let after = next_message(&f, &mut sub);
    assert_eq!((after.index, inline(&after)), (Sequence(4), "after"));
    let texts: Vec<_> = messages(&f).iter().map(|m| inline(m).to_owned()).collect();
    assert_eq!(texts, ["zero", "one", "answer", "followup", "after"]);
}
#[test]
fn late_delivery_on_never_hydrated_run_invalidates_its_thread() {
    let f = Fixture::with_history_on(current_thread(), |store, root| {
        seed_thread(store, root, "thread-2", "run-2", "Second");
        receipt(
            store,
            "run-1",
            "late",
            "followup",
            100,
            storage::HostInputStatus::Accepted,
        );
        for (at, text) in [(90, "before"), (110, "answer"), (120, "more")] {
            let event = stamped(at, answer("run-1", text));
            store.handle().append_event(None, &event).unwrap();
        }
        let event = stamped(130, answer("run-2", "other"));
        store.handle().append_event(None, &event).unwrap();
    });
    let mut sub = f.subscribe();
    let rows = row_meter(&f);
    f.store
        .handle()
        .transition_host_inputs(&[storage::HostInputTransition {
            prompt_id: "late".into(),
            status: storage::HostInputStatus::Delivered,
            reason: None,
        }])
        .unwrap();
    f.host.projection().refresh().unwrap();
    expect_invalidated(&f, &mut sub, "thread-1");
    assert_eq!(rows.counts().rows_fetched, 6);
    let texts: Vec<_> = messages(&f)
        .iter()
        .filter(|m| m.run.as_str() == "run-1")
        .map(|m| inline(m).to_owned())
        .collect();
    assert_eq!(texts, ["before", "followup", "answer", "more"]);
    let mut sub = f.subscribe();
    saved_event(&f, 140, answer("run-1", "next"));
    f.host.projection().refresh().unwrap();
    let next = next_message(&f, &mut sub);
    assert_eq!((next.index, inline(&next)), (Sequence(4), "next"));
}
#[test]
fn hydration_reads_only_that_runs_rows() {
    for other in [10, 200] {
        let f = Fixture::with_history_on(current_thread(), |store, root| {
            seed_thread(store, root, "thread-2", "run-2", "Second");
            for i in 0..other {
                let event = stamped(i, answer("run-2", &format!("other {i}")));
                store.handle().append_event(None, &event).unwrap();
                if i < 5 {
                    let event = stamped(i, answer("run-1", &format!("own {i}")));
                    store.handle().append_event(None, &event).unwrap();
                }
            }
        });
        let mut sub = f.subscribe();
        let rows = row_meter(&f);
        saved_event(&f, other, answer("run-1", "appended"));
        f.host.projection().refresh().unwrap();
        let message = next_message(&f, &mut sub);
        assert_eq!((message.index, inline(&message)), (Sequence(5), "appended"));
        assert_eq!(rows.counts().rows_fetched, 6, "{other} rows of another run");
    }
}
#[test]
fn history_cursor_rejects_retained_row_removal_or_deleted_run() {
    for direction in [HistoryDirection::Forward, HistoryDirection::Backward] {
        let history = |page| {
            let Query::Conversation(ConversationQuery::ReadCommittedHistory(mut q)) = history(page)
            else {
                unreachable!()
            };
            q.direction = direction;
            Query::Conversation(ConversationQuery::ReadCommittedHistory(q))
        };
        for delete_run in [false, true] {
            let f = Fixture::new();
            let first_id = saved_event(
                &f,
                10,
                MessageEvent::MessageCompleted {
                    run_id: "run-1".into(),
                    text: "first".into(),
                },
            );
            saved_event(
                &f,
                20,
                MessageEvent::MessageCompleted {
                    run_id: "run-1".into(),
                    text: "second".into(),
                },
            );
            if delete_run {
                f.thread("thread-1", "run-2", "First");
                saved_event(
                    &f,
                    30,
                    MessageEvent::MessageCompleted {
                        run_id: "run-2".into(),
                        text: "third".into(),
                    },
                );
            }
            let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
                f.query(history(PageRequest {
                    cursor: None,
                    limit: 1,
                }))
            else {
                panic!()
            };
            let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
            if delete_run {
                db.execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('run-1','thread-1','family')", []).unwrap();
            } else {
                db.execute("DELETE FROM events WHERE id=?1", [first_id])
                    .unwrap();
            }
            let err = f
                .host
                .handle_query(
                    &SessionId::new("session").unwrap(),
                    &history(PageRequest {
                        cursor: page.next_cursor,
                        limit: 1,
                    }),
                    &workbench_host::provenance::local_desktop(),
                )
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict);
        }
    }
}

#[test]
fn large_delivered_input_is_deferred_and_initial_prompt_still_deduplicates() {
    let f = Fixture::new();
    let body = "😀".repeat(20_000);
    input(
        &f,
        "initial-large",
        &body,
        10,
        storage::HostInputStatus::Delivered,
    );
    saved_event(
        &f,
        20,
        event_bus::LifecycleEvent::TaskPromptPublished {
            run_id: "run-1".into(),
            agent_name: "Worker".into(),
            role: "Worker".into(),
            parent_run_id: None,
            prompt: body.clone(),
            user_text: Some(body.clone()),
            skills: vec![],
        },
    );
    input(
        &f,
        "inline-boundary",
        &"a".repeat(16384),
        30,
        storage::HostInputStatus::Delivered,
    );
    input(
        &f,
        "deferred-boundary",
        &"b".repeat(16385),
        40,
        storage::HostInputStatus::Delivered,
    );
    let headers = f
        .runtime
        .with_storage_reader(|db| db.delivered_host_input_history("run-1"))
        .unwrap()
        .unwrap();
    assert_eq!(headers.len(), 3);
    assert_eq!(headers[1].text.as_ref().map(String::len), Some(16384));
    assert!(headers[2].text.is_none());
    assert!(headers[0].text.is_none());
    assert_eq!(headers[0].text_bytes, body.len() as u64);
    let items = messages(&f);
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].role, MessageRole::User);
    assert!(matches!(&items[1].content, MessageContent::Inline { text } if text.len() == 16384));
    assert!(matches!(&items[2].content, MessageContent::Body(_)));
    let MessageContent::Body(reference) = &items[0].content else {
        panic!("large receipt is deferred")
    };
    let QueryReply::Projection(ProjectionReply::Body(chunk)) =
        f.query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: reference.body_id.clone(),
            offset: ByteOffset(0),
            max_bytes: 65536,
        })))
    else {
        panic!()
    };
    assert_eq!(chunk.text, body[..65536]);
    assert_eq!(chunk.next_offset, Some(ByteOffset(65536)));
    f.tombstone();
    let err = f
        .host
        .projection()
        .query(&Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: reference.body_id.clone(),
            offset: ByteOffset(0),
            max_bytes: 65536,
        })))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[test]
fn approval_registered_and_decided_between_refreshes_still_emits_changed() {
    for web in [true, false] {
        // The current-thread executor cannot consume registration notifications
        // until recv() is awaited: both canonical mutations precede any refresh.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut f = Fixture::with_runtime(rt);
        let mut sub = f.subscribe();
        let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
        let approval = registry
            .register(
                ApprovalRequest {
                    kind: sandbox::approval::ApprovalWaitKind::Prepared,
                    run_id: "run-1",
                    thread_id: Some("thread-1"),
                    tool_name: "shell",
                    call_id: "immediate",
                    input: None,
                },
                Duration::from_secs(3600),
            )
            .unwrap();
        let pending = registry.get(approval.id()).unwrap();
        if web {
            f.host
                .handle_request(
                    &SessionId::new("immediate-session").unwrap(),
                    &RequestId::new("immediate-request").unwrap(),
                    Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
                        approval_id: ApprovalId::new(&pending.id.value).unwrap(),
                        core_epoch: InstanceEpoch(pending.id.core_epoch),
                        approval_revision: Revision(pending.revision),
                        decision: ApprovalDecision::Approve,
                    })),
                    common::web(),
                )
                .unwrap();
        } else {
            registry
                .resolve(
                    approval.id(),
                    pending.revision,
                    sandbox::approval::ApprovalDecision::Approve,
                    sandbox::approval::ApprovalProvenance::DESKTOP,
                )
                .unwrap();
        }
        let changed = f.rt.block_on(async {
            loop {
                let e = sub.recv().await.unwrap();
                if let UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) = e.event
                    && approval.state == workbench_protocol::views::ApprovalState::Approved
                {
                    break approval;
                }
            }
        });
        assert_eq!(changed.id.as_str(), pending.id.value);
        assert_eq!(
            changed.decided_by.unwrap().surface,
            if web {
                workbench_protocol::envelope::Surface::Web
            } else {
                workbench_protocol::envelope::Surface::Desktop
            }
        );
        assert_eq!(
            f.rt.block_on(approval.wait()),
            sandbox::approval::ApprovalOutcome::Approved
        );
    }
}

#[test]
fn deferred_multipart_finish_retains_distinct_descriptor_shapes_without_prereading_bodies() {
    let f = Fixture::new();
    let mut sub = f.subscribe();
    let meter = read_meter(&f);
    let part = "片".repeat(10_000);
    for index in 0..2 {
        saved_event(
            &f,
            10 + index as u64,
            MessageEvent::MessagePart {
                run_id: "run-1".into(),
                response_id: "large-response".into(),
                text: part.clone(),
                index,
                total: 2,
            },
        );
    }
    let committed = next_message(&f, &mut sub);
    saved_event(
        &f,
        12,
        MessageEvent::FinalResultPublished {
            run_id: "run-1".into(),
            text: part.repeat(2),
        },
    );
    let finish = next_message(&f, &mut sub);
    assert_eq!(finish.index, Sequence(1));
    let page = messages(&f);
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].run, committed.run);
    assert_eq!(page[0].index, committed.index);
    assert_eq!(page[0].role, committed.role);
    saved_event(
        &f,
        13,
        MessageEvent::FinalResultPublished {
            run_id: "run-1".into(),
            text: "別".repeat(20_000),
        },
    );
    let distinct = next_message(&f, &mut sub);
    assert_eq!(distinct.index.get(), 2);
    assert_eq!(messages(&f).len(), 3);
    assert_eq!(
        meter.counts(),
        storage::test_support::BodyReadCounts::default()
    );
    let MessageContent::Body(reference) = committed.content else {
        panic!()
    };
    let QueryReply::Projection(ProjectionReply::Body(chunk)) =
        f.query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: reference.body_id,
            offset: ByteOffset(0),
            max_bytes: 65536,
        })))
    else {
        panic!()
    };
    assert_eq!(chunk.text, part.repeat(2));
    assert_eq!(
        meter.counts(),
        storage::test_support::BodyReadCounts {
            calls: 2,
            bytes: 60_000
        }
    );
}

fn current_thread_fixture() -> Fixture {
    Fixture::with_runtime(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    )
}
fn read_meter(f: &Fixture) -> std::sync::Arc<storage::test_support::BodyReadMeter> {
    f.runtime
        .with_storage_reader(|db| Ok(storage::test_support::meter_full_body_reads(db)))
        .unwrap()
        .unwrap()
}
#[test]
fn history_and_subscription_do_not_resolve_missing_or_corrupt_page_external_bodies() {
    for multipart in [false, true] {
        for missing in [false, true] {
            let f = current_thread_fixture();
            saved_event(
                &f,
                5,
                MessageEvent::MessageCompleted {
                    run_id: "run-1".into(),
                    text: "first".into(),
                },
            );
            let part = "片".repeat(10_000);
            if multipart {
                for index in 0..2 {
                    saved_event(
                        &f,
                        10 + index as u64,
                        MessageEvent::MessagePart {
                            run_id: "run-1".into(),
                            response_id: "large".into(),
                            text: part.clone(),
                            index,
                            total: 2,
                        },
                    );
                }
            } else {
                saved_event(
                    &f,
                    10,
                    MessageEvent::MessageCompleted {
                        run_id: "run-1".into(),
                        text: part.repeat(2),
                    },
                );
            }
            saved_event(
                &f,
                12,
                MessageEvent::FinalResultPublished {
                    run_id: "run-1".into(),
                    text: part.repeat(2),
                },
            );
            let db = rusqlite::Connection::open(f.dir.path().join("host.db")).unwrap();
            // Deliberately damage only a content blob, never its event descriptor.
            db.pragma_update(None, "foreign_keys", false).unwrap();
            let damaged = db.execute(if missing {
                "DELETE FROM content_blobs WHERE id=(SELECT MIN(id) FROM content_blobs)"
            } else {
                "UPDATE content_blobs SET data=X'00' WHERE id=(SELECT MIN(id) FROM content_blobs)"
            }, []).unwrap();
            assert_eq!(damaged, 1);
            let meter = read_meter(&f);
            let mut sub = f.subscribe();
            let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
                f.query(history(PageRequest {
                    cursor: None,
                    limit: 1,
                }))
            else {
                panic!()
            };
            assert_eq!(page.items.len(), 1);
            assert_eq!(
                page.items[0].content,
                MessageContent::Inline {
                    text: "first".into()
                }
            );
            assert!(page.next_cursor.is_some());
            // Single digest equality still deduplicates a finish whose blob is
            // unavailable; incomparable multipart descriptors remain separate.
            let all = messages(&f);
            assert_eq!(all.len(), if multipart { 3 } else { 2 });
            saved_event(
                &f,
                20,
                MessageEvent::MessageCompleted {
                    run_id: "run-1".into(),
                    text: "after".into(),
                },
            );
            let after = next_message(&f, &mut sub);
            assert_eq!(after.index, Sequence(if multipart { 3 } else { 2 }));
            assert_eq!(
                after.content,
                MessageContent::Inline {
                    text: "after".into()
                }
            );
            assert_eq!(
                meter.counts(),
                storage::test_support::BodyReadCounts::default()
            );
        }
    }
}
#[test]
fn small_history_pages_and_subscription_updates_read_no_large_input_bodies() {
    let f = current_thread_fixture();
    let body = "😀".repeat(20_000);
    for n in 0..3 {
        let run = format!("run-{}", n + 1);
        f.thread("thread-1", &run, "First");
        input_for(
            &f,
            &run,
            &format!("{run}-initial"),
            &body,
            10 + n * 100,
            storage::HostInputStatus::Delivered,
        );
        // Older events without user_text can contain expanded instructions:
        // receipt/run/order identity, not text equality, establishes the link.
        saved_event(
            &f,
            (20 + n * 100) as u64,
            event_bus::LifecycleEvent::TaskPromptPublished {
                run_id: run.clone(),
                agent_name: "Worker".into(),
                role: "Worker".into(),
                parent_run_id: None,
                prompt: "expanded instructions, not the human text".into(),
                user_text: None,
                skills: vec![],
            },
        );
        input_for(
            &f,
            &run,
            &format!("{run}-followup"),
            &body,
            40 + n * 100,
            storage::HostInputStatus::Delivered,
        );
    }
    let meter = read_meter(&f);
    let mut cursor = None;
    let mut items = vec![];
    for _ in 0..6 {
        let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) =
            f.query(history(PageRequest { cursor, limit: 1 }))
        else {
            panic!()
        };
        assert_eq!(page.items.len(), 1);
        cursor = page.next_cursor;
        items.extend(page.items);
    }
    assert!(cursor.is_none());
    assert!(
        items
            .iter()
            .all(|m| m.role == MessageRole::User && matches!(m.content, MessageContent::Body(_)))
    );
    for n in 1..=3 {
        let run = format!("run-{n}");
        let indices: Vec<_> = items
            .iter()
            .filter(|m| m.run.as_str() == run)
            .map(|m| m.index)
            .collect();
        assert_eq!(indices, [Sequence(0), Sequence(1)]);
    }
    let mut sub = f.subscribe();
    input(
        &f,
        "new-followup",
        &body,
        1000,
        storage::HostInputStatus::Delivered,
    );
    f.runtime
        .event_bus()
        .emit(Event::new(event_bus::LifecycleEvent::HostInputDelivered {
            run_id: "run-1".into(),
            prompt_id: "new-followup".into(),
        }));
    let changed = next_message(&f, &mut sub);
    assert_eq!(changed.index, Sequence(2));
    assert!(matches!(changed.content, MessageContent::Body(_)));
    assert_eq!(
        meter.counts(),
        storage::test_support::BodyReadCounts::default()
    );
    // Positive control proves the meter measures actual full bytes, not the
    // bounded wire chunk, when the caller explicitly asks for one body.
    let MessageContent::Body(reference) = &items[0].content else {
        panic!()
    };
    let QueryReply::Projection(ProjectionReply::Body(chunk)) =
        f.query(Query::Projection(ProjectionQuery::ReadBody(ReadBody {
            body_id: reference.body_id.clone(),
            offset: ByteOffset(0),
            max_bytes: 65536,
        })))
    else {
        panic!()
    };
    assert_eq!(chunk.text.len(), 65536);
    assert_eq!(
        meter.counts(),
        storage::test_support::BodyReadCounts {
            calls: 1,
            bytes: body.len() as u64
        }
    );
}
#[test]
fn first_delivered_followup_is_not_mistaken_for_the_runs_initial_receipt() {
    let f = current_thread_fixture();
    input(
        &f,
        "z-initial",
        "initial",
        10,
        storage::HostInputStatus::Accepted,
    );
    input(
        &f,
        "a-followup",
        "followup",
        10,
        storage::HostInputStatus::Delivered,
    );
    saved_event(
        &f,
        20,
        event_bus::LifecycleEvent::TaskPromptPublished {
            run_id: "run-1".into(),
            agent_name: "Worker".into(),
            role: "Worker".into(),
            parent_run_id: None,
            prompt: "initial".into(),
            user_text: Some("initial".into()),
            skills: vec![],
        },
    );
    // Same timestamps and reverse lexical IDs must not override the durable
    // acceptance sequence when determining which submission supplied the task.
    let headers = f
        .runtime
        .with_storage_reader(|db| db.delivered_host_input_history("run-1"))
        .unwrap()
        .unwrap();
    assert_eq!(headers.len(), 1);
    assert!(!headers[0].first_in_run);
    let items = messages(&f);
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].content,
        MessageContent::Inline {
            text: "followup".into()
        }
    );
    assert_eq!(
        items[1].content,
        MessageContent::Inline {
            text: "initial".into()
        }
    );
}

#[test]
fn receipt_link_deduplicates_initial_task_copies_but_keeps_changed_instructions() {
    let f = current_thread_fixture();
    input(
        &f,
        "initial",
        "human input",
        10,
        storage::HostInputStatus::Delivered,
    );
    for (at, prompt) in [
        (20, "expanded initial task"),
        (30, "changed instructions"),
        (40, "expanded initial task"),
    ] {
        saved_event(
            &f,
            at,
            event_bus::LifecycleEvent::TaskPromptPublished {
                run_id: "run-1".into(),
                agent_name: "Worker".into(),
                role: "Worker".into(),
                parent_run_id: None,
                prompt: prompt.into(),
                user_text: None,
                skills: vec![],
            },
        );
    }
    let items = messages(&f);
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].content,
        MessageContent::Inline {
            text: "human input".into()
        }
    );
    assert_eq!(
        items[1].content,
        MessageContent::Inline {
            text: "changed instructions".into()
        }
    );
}

fn approval_input_request(ticket: &sandbox::approval::PendingApproval) -> GetApprovalInput {
    GetApprovalInput {
        approval_id: ApprovalId::new(&ticket.id().value).unwrap(),
        core_epoch: InstanceEpoch(ticket.id().core_epoch),
        approval_revision: Revision(1),
        offset: ByteOffset(0),
        max_bytes: 65_536,
    }
}
fn query_error(f: &Fixture, query: Query) -> ErrorCode {
    f.host
        .handle_query(
            &SessionId::new("session").unwrap(),
            &query,
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap_err()
        .code
}
#[test]
fn complete_approval_input_chunks_bind_identity_and_recheck_resolution() {
    let mut f = current_thread_fixture();
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let input = serde_json::json!({"command":"あ".repeat(35_000)});
    let ticket = registry
        .register(
            ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "run-1",
                thread_id: Some("thread-1"),
                tool_name: "shell",
                call_id: "large",
                input: Some(input.clone()),
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let mut request = approval_input_request(&ticket);
    let QueryReply::Approvals(ApprovalsReply::Approvals(list)) =
        f.query(Query::Approvals(ApprovalsQuery::ListApprovals(pending())))
    else {
        panic!()
    };
    let view = &list.items[0];
    assert!(view.summary_truncated);
    assert_eq!(view.input_bytes.get(), input.to_string().len() as u64);
    let mut complete = String::new();
    let mut second = None;
    loop {
        let QueryReply::Approvals(ApprovalsReply::ApprovalInput(chunk)) = f.query(
            Query::Approvals(ApprovalsQuery::GetApprovalInput(request.clone())),
        ) else {
            panic!()
        };
        QueryReply::Approvals(ApprovalsReply::ApprovalInput(chunk.clone()))
            .validate(&Default::default())
            .unwrap();
        assert_eq!(chunk.approval_id, request.approval_id);
        assert_eq!(chunk.core_epoch, request.core_epoch);
        assert_eq!(chunk.approval_revision, request.approval_revision);
        assert_eq!(chunk.offset.get(), complete.len() as u64);
        assert!(chunk.text.len() <= 65_536);
        complete.push_str(&chunk.text);
        let Some(next) = chunk.next_offset else { break };
        second.get_or_insert(next);
        request.offset = next;
    }
    assert_eq!(complete, input.to_string());
    request.offset = ByteOffset(complete.len() as u64);
    let QueryReply::Approvals(ApprovalsReply::ApprovalInput(eof)) = f.query(Query::Approvals(
        ApprovalsQuery::GetApprovalInput(request.clone()),
    )) else {
        panic!()
    };
    assert!(eof.text.is_empty());
    assert!(eof.next_offset.is_none());
    for (offset, max_bytes, code) in [
        (ByteOffset(13), 65_536, ErrorCode::InvalidRequest),
        (ByteOffset(u64::MAX), 65_536, ErrorCode::InvalidRequest),
        (ByteOffset(0), 3, ErrorCode::InvalidRequest),
        (ByteOffset(0), 65_537, ErrorCode::InvalidRequest),
    ] {
        let mut bad = request.clone();
        bad.offset = offset;
        bad.max_bytes = max_bytes;
        assert_eq!(
            query_error(&f, Query::Approvals(ApprovalsQuery::GetApprovalInput(bad))),
            code
        );
    }
    let mut bad = request.clone();
    bad.core_epoch = InstanceEpoch(request.core_epoch.get() + 1);
    assert_eq!(
        query_error(&f, Query::Approvals(ApprovalsQuery::GetApprovalInput(bad))),
        ErrorCode::StaleEpoch
    );
    let mut bad = request.clone();
    bad.approval_revision = Revision(2);
    assert_eq!(
        query_error(&f, Query::Approvals(ApprovalsQuery::GetApprovalInput(bad))),
        ErrorCode::StaleRevision
    );
    let mut bad = request.clone();
    bad.approval_id = ApprovalId::new("unknown").unwrap();
    assert_eq!(
        query_error(&f, Query::Approvals(ApprovalsQuery::GetApprovalInput(bad))),
        ErrorCode::NotFound
    );
    f.host
        .handle_request(
            &SessionId::new("session").unwrap(),
            &RequestId::new("resolve-input").unwrap(),
            Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
                approval_id: request.approval_id.clone(),
                core_epoch: request.core_epoch,
                approval_revision: request.approval_revision,
                decision: ApprovalDecision::Deny,
            })),
            common::web(),
        )
        .unwrap();
    request.offset = second.unwrap();
    assert_eq!(
        query_error(
            &f,
            Query::Approvals(ApprovalsQuery::GetApprovalInput(request))
        ),
        ErrorCode::AlreadyResolved
    );
    assert_eq!(
        f.rt.block_on(ticket.wait()),
        sandbox::approval::ApprovalOutcome::Denied
    );
}

#[test]
fn approval_input_and_decisions_preserve_the_shared_thread_and_run_tombstone_fences() {
    for thread_deleted in [true, false] {
        let mut f = current_thread_fixture();
        let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
        let ticket = registry
            .register(
                ApprovalRequest {
                    kind: sandbox::approval::ApprovalWaitKind::Prepared,
                    run_id: "run-1",
                    thread_id: Some("thread-1"),
                    tool_name: "shell",
                    call_id: "thread-deletion",
                    input: Some(serde_json::json!({"command":"must not execute"})),
                },
                Duration::from_secs(3600),
            )
            .unwrap();
        let mut tombstones = storage::thread_retention::TombstoneSet::default();
        if thread_deleted {
            tombstones.threads.insert("thread-1".into());
        } else {
            tombstones.runs.insert("run-1".into());
        }
        f.runtime
            .set_tombstone_guard(runtime::thread_retention::TombstoneGuard::new(tombstones))
            .unwrap();
        let request = approval_input_request(&ticket);
        assert_eq!(
            query_error(
                &f,
                Query::Approvals(ApprovalsQuery::GetApprovalInput(request.clone()))
            ),
            ErrorCode::NotFound
        );
        assert_eq!(
            f.host
                .full_approval_input(
                    &request.approval_id,
                    request.core_epoch,
                    request.approval_revision,
                    &common::web()
                )
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            f.host
                .handle_command(
                    Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
                        approval_id: request.approval_id,
                        core_epoch: request.core_epoch,
                        approval_revision: request.approval_revision,
                        decision: ApprovalDecision::Approve,
                    })),
                    common::web()
                )
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            registry.get(ticket.id()).unwrap().state,
            ApprovalState::Pending
        );
    }
}

#[test]
fn approval_input_rejects_expired_cancelled_oversized_and_deleted_entries() {
    let f = current_thread_fixture();
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let register = |input, timeout| {
        registry
            .register(
                ApprovalRequest {
                    kind: sandbox::approval::ApprovalWaitKind::Prepared,
                    run_id: "run-1",
                    thread_id: Some("thread-1"),
                    tool_name: "shell",
                    call_id: "input",
                    input,
                },
                timeout,
            )
            .unwrap()
    };
    let expired = register(Some(serde_json::json!("input")), Duration::ZERO);
    assert_eq!(
        query_error(
            &f,
            Query::Approvals(ApprovalsQuery::GetApprovalInput(approval_input_request(
                &expired
            )))
        ),
        ErrorCode::AlreadyResolved
    );
    let cancelled = register(None, Duration::from_secs(3600));
    let request = approval_input_request(&cancelled);
    let QueryReply::Approvals(ApprovalsReply::ApprovalInput(empty)) = f.query(Query::Approvals(
        ApprovalsQuery::GetApprovalInput(request.clone()),
    )) else {
        panic!()
    };
    assert_eq!(empty.total_bytes, ByteOffset(0));
    assert!(empty.text.is_empty());
    drop(cancelled);
    assert_eq!(
        query_error(
            &f,
            Query::Approvals(ApprovalsQuery::GetApprovalInput(request))
        ),
        ErrorCode::AlreadyResolved
    );
    let oversized = register(
        Some(serde_json::json!("a".repeat(1024 * 1024))),
        Duration::from_secs(3600),
    );
    assert_eq!(
        query_error(
            &f,
            Query::Approvals(ApprovalsQuery::GetApprovalInput(approval_input_request(
                &oversized
            )))
        ),
        ErrorCode::LimitExceeded
    );
    let deleted = register(Some(serde_json::json!({"x":1})), Duration::from_secs(3600));
    let request = approval_input_request(&deleted);
    let QueryReply::Approvals(ApprovalsReply::Approvals(list)) =
        f.query(Query::Approvals(ApprovalsQuery::ListApprovals(pending())))
    else {
        panic!()
    };
    assert!(!list.items[0].summary_truncated);
    f.tombstone();
    assert_eq!(
        query_error(
            &f,
            Query::Approvals(ApprovalsQuery::GetApprovalInput(request))
        ),
        ErrorCode::NotFound
    );
}

#[test]
fn snapshot_query_reads_every_frozen_item_after_connection_closure() {
    let f = current_thread_fixture();
    for i in 2..=48 {
        f.thread(&format!("thread-{i}"), &format!("run-{i}"), "next");
    }
    let mut q = UserQuestion::new_single(
        "snapshotquestion",
        "run-1",
        "run-1",
        "chat:Worker:thread-1",
        "format?",
        vec![],
        true,
    );
    q.responder = Some(event_bus::lane::QuestionResponder::User);
    f.store.handle().create_user_question(&q).unwrap();
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let _approval = registry
        .register(
            ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "run-1",
                thread_id: Some("thread-1"),
                tool_name: "shell",
                call_id: "snapshot",
                input: Some(serde_json::json!({"command":"echo hi"})),
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let sub = f.subscribe();
    let id = sub.started.snapshot_id.clone().unwrap();
    let high_water = sub.started.high_water;
    let initial = sub.started.initial_page.as_ref().unwrap().clone();
    assert_eq!(initial.items.len(), 50);
    f.host
        .projection()
        .unsubscribe(&sub.started.subscription_id);
    drop(sub);
    f.thread("later", "run-later", "not in this cut");
    let mut items = initial.items;
    let mut cursor = initial.next_cursor;
    while let Some(next) = cursor {
        // A different HTTP session needs no live subscription identifier.
        let QueryReply::Projection(ProjectionReply::Snapshot(reply)) = f
            .host
            .handle_query(
                &SessionId::new("another-connection").unwrap(),
                &Query::Projection(ProjectionQuery::ReadSnapshot(ReadSnapshot {
                    snapshot_id: id.clone(),
                    page: PageRequest {
                        cursor: Some(next),
                        limit: 17,
                    },
                })),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(reply.snapshot_id, id);
        assert_eq!(reply.high_water, high_water);
        assert_eq!(reply.page.snapshot_revision, initial.snapshot_revision);
        cursor = reply.page.next_cursor;
        items.extend(reply.page.items);
    }
    assert_eq!(items.len(), 100);
    let mut keys = std::collections::BTreeSet::new();
    for item in items {
        let key = match item {
            SnapshotItem::CoreStatus(_) => "status".into(),
            SnapshotItem::Project(p) => format!("project:{}", p.id),
            SnapshotItem::Thread(t) => {
                assert_ne!(t.id.as_str(), "later");
                format!("thread:{}", t.id)
            }
            SnapshotItem::Run(r) => format!("run:{}", r.id),
            SnapshotItem::ToolActivity(t) => format!("tool:{}:{}", t.run, t.call_id),
            SnapshotItem::Compaction(c) => format!("compaction:{}:{}", c.run, c.operation),
            SnapshotItem::ShellJob(j) => format!("shell:{}:{}", j.run, j.job_uid),
            SnapshotItem::Question(q) => format!("question:{}", q.id),
            SnapshotItem::Approval(a) => format!("approval:{}", a.id),
        };
        assert!(keys.insert(key), "duplicate snapshot item");
    }
    assert_eq!(keys.iter().filter(|k| k.starts_with("thread:")).count(), 48);
    assert_eq!(
        keys.iter().filter(|k| k.starts_with("question:")).count(),
        1
    );
    assert_eq!(
        keys.iter().filter(|k| k.starts_with("approval:")).count(),
        1
    );
    // Count retention is independent of connection closure too.
    for _ in 0..4 {
        let _ = f.subscribe();
    }
    assert_eq!(
        query_error(
            &f,
            Query::Projection(ProjectionQuery::ReadSnapshot(ReadSnapshot {
                snapshot_id: id,
                page: PageRequest::default()
            }))
        ),
        ErrorCode::ResyncRequired
    );
}

#[test]
fn backward_history_pages_from_tail_are_frozen_chronological_and_metadata_only() {
    let f = current_thread_fixture();
    let meter = read_meter(&f);
    for i in 0..5 {
        saved_event(
            &f,
            10 + i,
            MessageEvent::MessageCompleted {
                run_id: "run-1".into(),
                text: format!("{i}{}", "片".repeat(10_000)),
            },
        );
    }
    let read = |request: ReadCommittedHistory| {
        let QueryReply::Conversation(ConversationReply::CommittedHistory(page)) = f.query(
            Query::Conversation(ConversationQuery::ReadCommittedHistory(request)),
        ) else {
            panic!()
        };
        page
    };
    let mut request = ReadCommittedHistory {
        thread: ThreadId::new("thread-1").unwrap(),
        run: None,
        direction: HistoryDirection::Backward,
        page: PageRequest {
            cursor: None,
            limit: 2,
        },
    };
    let tail = read(request.clone());
    assert_eq!(
        tail.items.iter().map(|m| m.index.get()).collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert!(
        tail.items
            .iter()
            .all(|m| matches!(m.content, MessageContent::Body(_)))
    );
    saved_event(
        &f,
        20,
        MessageEvent::MessageCompleted {
            run_id: "run-1".into(),
            text: "new after cut".into(),
        },
    );
    request.page.cursor = tail.next_cursor;
    let middle = read(request.clone());
    assert_eq!(middle.snapshot_revision, tail.snapshot_revision);
    assert_eq!(
        middle
            .items
            .iter()
            .map(|m| m.index.get())
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    let mut wrong = request.clone();
    wrong.direction = HistoryDirection::Forward;
    assert_eq!(
        query_error(
            &f,
            Query::Conversation(ConversationQuery::ReadCommittedHistory(wrong))
        ),
        ErrorCode::Conflict
    );
    request.page.cursor = middle.next_cursor;
    let head = read(request.clone());
    assert_eq!(
        head.items.iter().map(|m| m.index.get()).collect::<Vec<_>>(),
        vec![0]
    );
    assert!(head.next_cursor.is_none());
    assert_eq!(
        meter.counts(),
        storage::test_support::BodyReadCounts::default()
    );
    request.page.cursor = None;
    assert_eq!(
        read(request.clone()).items.last().unwrap().index,
        Sequence(5)
    );
    f.tombstone();
    assert_eq!(
        query_error(
            &f,
            Query::Conversation(ConversationQuery::ReadCommittedHistory(request))
        ),
        ErrorCode::NotFound
    );
}

#[test]
fn approval_input_masks_before_chunking_and_accepts_exactly_one_mib() {
    let f = current_thread_fixture();
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let secret = format!("sk-{}", "a".repeat(32));
    let raw = serde_json::json!(format!("{} {secret}", "x".repeat(65_520)));
    let ticket = registry
        .register(
            ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "run-1",
                thread_id: Some("thread-1"),
                tool_name: "shell",
                call_id: "mask",
                input: Some(raw),
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let mut request = approval_input_request(&ticket);
    let mut complete = String::new();
    loop {
        let QueryReply::Approvals(ApprovalsReply::ApprovalInput(chunk)) = f.query(
            Query::Approvals(ApprovalsQuery::GetApprovalInput(request.clone())),
        ) else {
            panic!()
        };
        complete.push_str(&chunk.text);
        let Some(next) = chunk.next_offset else { break };
        request.offset = next;
    }
    assert!(!complete.contains(&secret));
    assert!(complete.contains("[REDACTED:openai-style-key]"));
    let largest = registry
        .register(
            ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "run-1",
                thread_id: Some("thread-1"),
                tool_name: "shell",
                call_id: "maximum",
                input: Some(serde_json::json!("a".repeat(1024 * 1024 - 2))),
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let QueryReply::Approvals(ApprovalsReply::ApprovalInput(chunk)) = f.query(Query::Approvals(
        ApprovalsQuery::GetApprovalInput(approval_input_request(&largest)),
    )) else {
        panic!()
    };
    assert_eq!(chunk.total_bytes, ByteOffset(1024 * 1024));
    assert_eq!(chunk.text.len(), 65_536);
}

#[test]
fn a_query_needs_a_consistent_provenance_and_the_session_name_does_not_stand_in_for_one() {
    use workbench_protocol::envelope::{Actor, Provenance, Surface};
    let f = Fixture::new();
    let status = || Query::Lifecycle(LifecycleQuery::GetCoreStatus);
    let session = |name: &str| SessionId::new(name).unwrap();
    let desktop = workbench_host::provenance::local_desktop();
    // Each inconsistent pairing of actor, surface and run is refused before
    // anything is answered.
    let mut agent_with_interface = Provenance::agent(RunId::new("run-1").unwrap());
    agent_with_interface.surface = Surface::Desktop;
    let mut human_with_run = desktop.clone();
    human_with_run.agent_run_id = Some(RunId::new("run-1").unwrap());
    let mut human_without_surface = desktop.clone();
    human_without_surface.surface = Surface::None;
    let mut agent_without_run = Provenance::agent(RunId::new("run-1").unwrap());
    agent_without_run.agent_run_id = None;
    for inconsistent in [
        agent_with_interface,
        human_with_run,
        human_without_surface,
        agent_without_run,
    ] {
        let refused = f
            .host
            .handle_query(&session("session"), &status(), &inconsistent)
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidRequest, "{inconsistent:?}");
    }
    // The name a core uses for its own health query grants a client nothing: the
    // provenance decides, and a refused provenance stays refused under it.
    let mut impostor = desktop.clone();
    impostor.actor = Actor::Agent;
    assert!(
        f.host
            .handle_query(&session("core-health"), &status(), &impostor)
            .is_err()
    );
    let named = f
        .host
        .handle_query(&session("core-health"), &status(), &desktop)
        .unwrap();
    let plain = f
        .host
        .handle_query(&session("session"), &status(), &desktop)
        .unwrap();
    assert!(matches!(
        (&named, &plain),
        (
            QueryReply::Lifecycle(LifecycleReply::CoreStatus(_)),
            QueryReply::Lifecycle(LifecycleReply::CoreStatus(_))
        )
    ));
}

fn plain_question(nonce: &str, run: &str, body: &str) -> UserQuestion {
    let mut q = UserQuestion::new_group(
        nonce,
        run,
        run,
        "chat:Worker",
        "plain",
        0,
        vec![event_bus::QuestionPrompt {
            heading: "plain".into(),
            body: body.into(),
            options: vec![],
            blocking: true,
        }],
    )
    .remove(0);
    q.responder = Some(event_bus::lane::QuestionResponder::User);
    q
}

// Given: questions the core stored with a title past 1,024 bytes up to its 2,048-byte
//        maximum (Japanese and ASCII, the identifying word last), created in the
//        reverse of their ID order and across two runs
// When: a client lists them and another subscribes for a snapshot
// Then: every title arrives whole, and the creation order key follows creation on both
//       paths, not the ID, so a reconnect shows the same order
#[test]
fn long_question_titles_and_creation_order_reach_the_client_whole() {
    let f = Fixture::new();
    f.thread("thread-2", "run-2", "Second");
    // Mostly Japanese (3 bytes a character), the identifying word last, at 1,025 bytes (one
    // past the old cut) and at the 2,048-byte maximum.
    let japanese = |len: usize| {
        let title = format!("{}ID終端", "あ".repeat((len - "ID終端".len()) / 3));
        assert_eq!(title.len(), len);
        title
    };
    let over_old_cut = japanese(1025);
    let at_maximum = japanese(2048);
    let ascii = format!("{}END", "x".repeat(2045));
    assert_eq!(ascii.len(), 2048);
    let created = [
        ("qz", "run-1", over_old_cut.as_str()),
        ("qy", "run-1", at_maximum.as_str()),
        ("qm", "run-2", ascii.as_str()),
        ("qa", "run-1", "short"),
    ];
    for (id, run, title) in created {
        f.store
            .handle()
            .create_user_question(&plain_question(id, run, title))
            .unwrap();
    }
    let QueryReply::Questions(QuestionsReply::Questions(page)) =
        f.query(Query::Questions(QuestionsQuery::ListQuestions(pending())))
    else {
        panic!()
    };
    let snapshot = f.subscribe();
    let snapshot_questions: Vec<_> = snapshot
        .started
        .initial_page
        .as_ref()
        .unwrap()
        .items
        .iter()
        .filter_map(|item| match item {
            SnapshotItem::Question(q) => Some(q.clone()),
            _ => None,
        })
        .collect();
    for views in [page.items, snapshot_questions] {
        assert_eq!(views.len(), 4);
        let mut by_creation: Vec<_> = views.iter().collect();
        by_creation.sort_by_key(|q| q.sequence);
        let ids: Vec<_> = by_creation.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(
            ids,
            ["qz", "qy", "qm", "qa"].map(|nonce| UserQuestion::id_for(nonce, 0))
        );
        for (id, _, title) in created {
            let view = views
                .iter()
                .find(|q| q.id.as_str() == UserQuestion::id_for(id, 0))
                .unwrap();
            assert_eq!(view.body, title, "{id}");
            view.validate().unwrap();
        }
    }
}

// A lane question moves between the user and leads while subscribers watch it
// from every kind of scope. Only the scopes that stop seeing it may lose their
// stream, cut or resumable cursor; the epoch stays.
const REQUESTER: &str = "lane-thread";

struct Reroute {
    f: Fixture,
    _other: tempfile::TempDir,
}

impl Reroute {
    /// `lane-thread` and `lead-p1` are in project-1, `lead-p2` and `bystander`
    /// in project-2. The lane question starts out routed to `from`.
    fn new(from: Option<&str>) -> Self {
        use storage::{lane_delivery::*, lanes::*};
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let (runtime, store) = common::runtime_with_store_and_bus_capacity(dir.path(), 64);
        let host = common::host_with_two_projects(&rt, runtime.clone(), dir.path(), other.path());
        let f = Fixture {
            rt,
            dir,
            store,
            runtime,
            host,
        };
        for (thread, project, root) in [
            ("lead-p1", common::project(), f.dir.path()),
            (REQUESTER, common::project(), f.dir.path()),
            ("lead-p2", common::other_project(), other.path()),
            ("bystander", common::other_project(), other.path()),
        ] {
            seed_thread_in(
                &f.store,
                &project,
                root,
                thread,
                &format!("{thread}-root"),
                thread,
            );
        }
        f.store
            .handle()
            .create_lane(NewLane {
                lane_id: "lane".into(),
                thread_id: REQUESTER.into(),
                origin_thread_id: "lead-p1".into(),
                origin_run_id: "lead-p1-root".into(),
                creation_key: "key".into(),
                brief: LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "test".into(),
                    inputs: vec![],
                    deliverables: vec![],
                    acceptance_criteria: vec!["routing is visible".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
                start_seed: "seed".into(),
                project_id: Some(common::project().to_string()),
                project_root: Some(f.dir.path().to_string_lossy().into_owned()),
                title: None,
                at_ns: 1,
            })
            .unwrap();
        f.store
            .handle()
            .create_lane_question(
                "lane".into(),
                UserQuestion::new_single(
                    "qlane",
                    "lane-thread-root",
                    "lane-thread-root",
                    "lane",
                    "decide?",
                    vec![],
                    true,
                ),
                QuestionRequester {
                    run_id: "lane-thread-root".into(),
                    root_run_id: "lane-thread-root".into(),
                    thread_id: REQUESTER.into(),
                },
                LaneDeliveryBinding::Bound,
                2,
            )
            .unwrap();
        let this = Self { f, _other: other };
        this.write_route(from);
        this.f.host.projection().refresh().unwrap();
        this
    }
    /// Rewrites the question's canonical route without refreshing.
    fn write_route(&self, to: Option<&str>) {
        let db = rusqlite::Connection::open(self.f.dir.path().join("host.db")).unwrap();
        let payload: String = db
            .query_row(
                "SELECT payload FROM lane_question_routes WHERE question_id='question-qlane-0'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut route: serde_json::Value = serde_json::from_str(&payload).unwrap();
        route["responder"] = match to {
            Some(thread) => serde_json::json!({"kind": "lead", "thread_id": thread}),
            None => serde_json::json!({"kind": "user"}),
        };
        db.execute(
            "UPDATE lane_question_routes SET payload=?1, responder_thread_id=?2 WHERE question_id='question-qlane-0'",
            rusqlite::params![route.to_string(), to],
        )
        .unwrap();
    }
    fn reroute(&self, to: Option<&str>) {
        self.write_route(to);
        self.f.host.projection().refresh().unwrap();
    }
    fn subscribe(
        &self,
        scope: &SubscriptionScope,
        after: Option<EventCursor>,
    ) -> workbench_host::subscriptions::Subscription {
        self.f
            .host
            .projection()
            .subscribe_with_snapshot(&Subscribe {
                scope: scope.clone(),
                after,
            })
            .unwrap()
    }
    /// Everything a subscription holds now; the subscription is then ended.
    fn drain(&self, mut sub: workbench_host::subscriptions::Subscription) -> Drained {
        let drained = self.take(&mut sub);
        self.f
            .host
            .projection()
            .unsubscribe(&sub.started.subscription_id);
        drained
    }
    /// Everything a subscription holds now, leaving it subscribed.
    fn take(&self, sub: &mut workbench_host::subscriptions::Subscription) -> Drained {
        // Publication is synchronous, so what a subscription has is already
        // queued: poll until nothing is ready instead of waiting for an end.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut events = Vec::new();
        while let std::task::Poll::Ready(Some(event)) = std::pin::pin!(sub.recv()).poll(&mut cx) {
            events.push(event);
        }
        Drained {
            snapshot: sub.started.snapshot_id.is_some(),
            snapshot_questions: sub
                .started
                .initial_page
                .iter()
                .flat_map(|page| &page.items)
                .filter_map(|item| match item {
                    SnapshotItem::Question(q) => Some(lead_of(q)),
                    _ => None,
                })
                .collect(),
            questions: events
                .iter()
                .filter_map(|e| match &e.event {
                    UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
                        Some(lead_of(question))
                    }
                    _ => None,
                })
                .collect(),
            terminal: events.iter().find_map(|e| match &e.event {
                UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) => {
                    Some((*reason, e.cursor))
                }
                _ => None,
            }),
        }
    }
}

struct Drained {
    snapshot: bool,
    /// The lead of each question in the snapshot's first page; `None` is the user.
    snapshot_questions: Vec<Option<String>>,
    questions: Vec<Option<String>>,
    terminal: Option<(ResyncReason, EventCursor)>,
}

fn lead_of(question: &QuestionView) -> Option<String> {
    match &question.target {
        QuestionTarget::Lead { lead_thread, .. } => Some(lead_thread.as_str().to_owned()),
        QuestionTarget::User => None,
    }
}

fn reroute_scopes() -> Vec<SubscriptionScope> {
    let thread = |t: &str| SubscriptionScope::Thread {
        thread: ThreadId::new(t).unwrap(),
    };
    vec![
        SubscriptionScope::All,
        SubscriptionScope::Management,
        thread(REQUESTER),
        thread("lead-p1"),
        thread("lead-p2"),
        thread("bystander"),
        SubscriptionScope::Project {
            project: common::project(),
        },
        SubscriptionScope::Project {
            project: common::other_project(),
        },
    ]
}

/// Whether `scope` sees the question while it is routed to `lead`: written out
/// per scope rather than derived from the host's own routing.
fn sees(scope: &SubscriptionScope, lead: Option<&str>) -> bool {
    // A question the lead still has to decide is not shown to anyone: it becomes visible
    // only once it is routed to the user.
    if lead.is_some() {
        return false;
    }
    match scope {
        SubscriptionScope::All | SubscriptionScope::AllWithSystemStats => true,
        SubscriptionScope::Management => false,
        SubscriptionScope::Thread { thread } => {
            thread.as_str() == REQUESTER || Some(thread.as_str()) == lead
        }
        SubscriptionScope::Project { project } => {
            project.as_str() == "project-1"
                || (project.as_str() == "project-2" && lead == Some("lead-p2"))
        }
    }
}

/// The projection keeps four frozen cuts, so a case watches four scopes at once.
fn reroute_case(from: Option<&str>, to: Option<&str>, scopes: Vec<SubscriptionScope>) {
    let r = Reroute::new(from);
    let p = r.f.host.projection().clone();
    let epoch = p.instance_epoch();
    struct Watcher {
        scope: SubscriptionScope,
        live: workbench_host::subscriptions::Subscription,
        before: EventCursor,
        cut: SnapshotId,
        first_page: Page<SnapshotItem>,
    }
    let watchers: Vec<Watcher> = scopes
        .into_iter()
        .map(|scope| {
            let live = r.subscribe(&scope, None);
            let cut = live.started.snapshot_id.clone().unwrap();
            let first_page = p
                .snapshot_page(
                    &cut,
                    &PageRequest {
                        cursor: None,
                        limit: 1,
                    },
                )
                .unwrap();
            let seen: Vec<_> = live
                .started
                .initial_page
                .iter()
                .flat_map(|page| &page.items)
                .filter_map(|item| match item {
                    SnapshotItem::Question(q) => Some(lead_of(q)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                seen,
                if sees(&scope, from) {
                    vec![from.map(str::to_owned)]
                } else {
                    vec![]
                },
                "{scope:?}: the baseline snapshot"
            );
            Watcher {
                before: live.started.high_water,
                scope,
                live,
                cut,
                first_page,
            }
        })
        .collect();

    r.reroute(to);
    // Continuing the paged cut taken before the change, before any new cut
    // is taken and evicts it.
    let watchers: Vec<_> = watchers
        .into_iter()
        .map(|w| {
            let rest = p.snapshot_page(
                &w.cut,
                &PageRequest {
                    cursor: w.first_page.next_cursor.clone(),
                    limit: 200,
                },
            );
            (w, rest)
        })
        .collect();

    assert_eq!(p.instance_epoch(), epoch, "{from:?} -> {to:?}: epoch");
    for (w, rest) in watchers {
        let name = format!("{from:?} -> {to:?} in {:?}", w.scope);
        let lost = sees(&w.scope, from) && !sees(&w.scope, to);
        let arrives = sees(&w.scope, to);
        let expected_questions = if arrives {
            vec![to.map(str::to_owned)]
        } else {
            vec![]
        };

        // Live delivery.
        let live = r.drain(w.live);
        assert_eq!(live.questions, expected_questions, "{name}: live");
        match (lost, live.terminal) {
            (true, Some((reason, cursor))) => {
                assert_eq!(reason, ResyncReason::CursorTooOld, "{name}");
                assert_eq!(cursor.core_epoch, w.before.core_epoch, "{name}");
                assert!(cursor.sequence > w.before.sequence, "{name}");
                // The terminal's own cursor must not resume the old state.
                let again = r.drain(r.subscribe(&w.scope, Some(cursor)));
                assert!(again.snapshot, "{name}: resume from the terminal");
                assert_eq!(
                    again.terminal.map(|(reason, _)| reason),
                    Some(ResyncReason::CursorTooOld),
                    "{name}"
                );
                assert!(again.questions.is_empty(), "{name}");
                assert!(again.snapshot_questions.is_empty(), "{name}");
            }
            (false, None) => {}
            (lost, terminal) => panic!("{name}: lost={lost} but terminal={terminal:?}"),
        }

        if lost {
            assert_eq!(
                rest.unwrap_err().code,
                ErrorCode::ResyncRequired,
                "{name}: page continuation"
            );
        } else {
            let first = if w.first_page.next_cursor.is_some() {
                w.first_page.items.as_slice()
            } else {
                &[]
            };
            let cut: Vec<_> = first
                .iter()
                .chain(&rest.unwrap().items)
                .filter_map(|item| match item {
                    SnapshotItem::Question(q) => Some(lead_of(q)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                cut,
                if sees(&w.scope, from) {
                    vec![from.map(str::to_owned)]
                } else {
                    vec![]
                },
                "{name}: the cut stays the cut"
            );
        }

        // Resuming from before the change.
        let replay = r.drain(r.subscribe(&w.scope, Some(w.before)));
        if lost {
            assert!(replay.snapshot, "{name}: replay falls back");
            assert_eq!(
                replay.terminal.map(|(reason, _)| reason),
                Some(ResyncReason::CursorTooOld),
                "{name}"
            );
            assert!(replay.questions.is_empty(), "{name}: no stale DTO");
        } else {
            assert!(!replay.snapshot, "{name}: replay resumes");
            assert_eq!(replay.terminal, None, "{name}");
            assert_eq!(replay.questions, expected_questions, "{name}: replay");
        }

        // A snapshot taken afterwards.
        let fresh = r.drain(r.subscribe(&w.scope, None));
        assert_eq!(
            fresh.snapshot_questions, expected_questions,
            "{name}: new snapshot"
        );
    }
}

#[test]
fn rerouting_a_question_ends_only_the_scopes_that_stop_seeing_it() {
    for (from, to) in [
        (Some("lead-p2"), None),
        (Some("lead-p1"), None),
        (Some("lead-p1"), Some("lead-p2")),
        (Some("lead-p2"), Some("lead-p1")),
    ] {
        for scopes in reroute_scopes().chunks(4) {
            reroute_case(from, to, scopes.to_vec());
        }
    }
}

/// What a client that resubscribes after every terminal pays for a run of
/// reroutes, each its own refresh. The numbers are the effect table of the PR.
#[derive(Default, Debug)]
struct Followed {
    resubscribes: usize,
    snapshots: usize,
    questions: usize,
}

#[test]
fn successive_reroutes_never_change_the_epoch_and_reach_every_all_subscriber_once() {
    log_capture::install();
    // A question never goes back to a lead once it is the user's, so the run is lead to lead
    // (nobody sees it) and then to the user (the one visible change).
    let route = [Some("lead-p2"), Some("lead-p1"), None];
    let r = Reroute::new(Some("lead-p1"));
    let p = r.f.host.projection().clone();
    let epoch = p.instance_epoch();
    let scopes = [SubscriptionScope::All, reroute_scopes()[4].clone()];
    let mut subs: Vec<_> = scopes.iter().map(|s| r.subscribe(s, None)).collect();
    let mut followed: Vec<Followed> = scopes.iter().map(|_| Followed::default()).collect();
    let mut epoch_changes = 0;
    for to in route {
        r.reroute(to);
        epoch_changes = p.instance_epoch().get() - epoch.get();
        for ((scope, sub), tally) in scopes.iter().zip(&mut subs).zip(&mut followed) {
            let seen = r.take(sub);
            tally.questions += seen.questions.len();
            if seen.terminal.is_some() {
                tally.resubscribes += 1;
                *sub = r.subscribe(scope, None);
                tally.snapshots += usize::from(sub.started.snapshot_id.is_some());
            }
        }
    }
    let [all, lead] = &followed[..] else { panic!() };
    eprintln!(
        "reroutes={} full_invalidations={epoch_changes} all={all:?} lead-p2={lead:?}",
        route.len()
    );
    assert_eq!(epoch_changes, 0);
    assert_eq!(p.instance_epoch(), epoch);
    // Each loss is logged as a scope revocation that leaves the epoch alone, and
    // none as an epoch change.
    let revoked = log_capture::scope_revocations(epoch.get());
    assert!(revoked.is_empty(), "{revoked:?}");
    assert!(
        revoked
            .iter()
            .all(|line| line.text("reason") == "QuestionScopeLost")
    );
    assert!(log_capture::epoch_changes(epoch.get()).is_empty());
    assert_eq!(
        (all.resubscribes, all.snapshots, all.questions),
        (0, 0, 1),
        "one QuestionChanged, when the user first sees the question, and no resubscription"
    );
    // A lead's conversation never sees the question, so nothing reaches it or ends its stream.
    assert_eq!(
        (lead.resubscribes, lead.snapshots, lead.questions),
        (0, 0, 0)
    );
}

#[test]
fn a_true_removal_still_ends_every_subscription_even_with_a_reroute_in_the_same_refresh() {
    log_capture::install();
    for with_reroute in [false, true] {
        let r = Reroute::new(Some("lead-p1"));
        let p = r.f.host.projection().clone();
        let epoch = p.instance_epoch();
        let watchers: Vec<_> = reroute_scopes()
            .into_iter()
            .map(|scope| (scope.clone(), r.subscribe(&scope, None)))
            .collect();
        let before = watchers[0].1.started.high_water;
        let db = rusqlite::Connection::open(r.f.dir.path().join("host.db")).unwrap();
        db.execute("INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('bystander','family',1)", []).unwrap();
        db.execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('bystander-root','bystander','family')", []).unwrap();
        if with_reroute {
            r.write_route(None);
        }
        p.refresh().unwrap();
        assert_eq!(
            p.instance_epoch().get(),
            epoch.get() + 1,
            "reroute={with_reroute}"
        );
        for (scope, sub) in watchers {
            let drained = r.drain(sub);
            assert_eq!(
                drained.terminal.map(|(reason, _)| reason),
                Some(ResyncReason::EpochChanged),
                "{scope:?} reroute={with_reroute}"
            );
        }
        // The reroute is no removal: only the tombstoned bystander is counted.
        let line = log_capture::the_epoch_change(epoch.get());
        assert_eq!(line.text("reason"), "Removed", "reroute={with_reroute}");
        assert_eq!(
            (
                line.number("threads_gone"),
                line.number("runs_gone"),
                line.number("questions_gone"),
                line.number("threads_moved"),
            ),
            (1, 1, 0, 0),
            "reroute={with_reroute}"
        );
        let resumed = r.drain(r.subscribe(&SubscriptionScope::All, Some(before)));
        assert_eq!(
            resumed.terminal.map(|(reason, _)| reason),
            Some(ResyncReason::EpochChanged)
        );
    }
}

#[test]
fn the_full_text_of_a_discord_reply_confirmation_is_read_only_by_a_human_interface() {
    let f = current_thread_fixture();
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let ticket = registry
        .register_discord_reply(
            sandbox::approval::DiscordReplyConfirmation {
                run_id: "run-1",
                thread_id: Some("thread-1"),
                call_id: "discord",
                input: serde_json::json!({"text": "OUTGOING-TEXT"}),
                summary: "Discord reply".into(),
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let query = Query::Approvals(ApprovalsQuery::GetApprovalInput(approval_input_request(
        &ticket,
    )));
    let ask = |provenance: &workbench_protocol::envelope::Provenance| {
        f.host
            .handle_query(&SessionId::new("session").unwrap(), &query, provenance)
    };
    let agent = workbench_protocol::envelope::Provenance::agent(
        workbench_protocol::ids::RunId::new("run-agent").unwrap(),
    );
    assert_eq!(
        ask(&agent).unwrap_err().code,
        ErrorCode::PermissionDenied,
        "an agent never reads the outgoing text"
    );
    let QueryReply::Approvals(ApprovalsReply::ApprovalInput(chunk)) =
        ask(&workbench_host::provenance::local_desktop()).unwrap()
    else {
        panic!("a human reads the input");
    };
    assert!(chunk.text.contains("OUTGOING-TEXT"));
}

/// A fixture whose model task runs only inside `block_on`, and an approval of `run-1` that
/// was approved by a command before anything could see it pending.
fn approved_before_any_refresh(
    bus_capacity: usize,
    before_the_decision: impl FnOnce(&Fixture),
) -> (Fixture, sandbox::approval::PendingApproval) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut f = Fixture::with_runtime_and_bus_capacity(rt, bus_capacity);
    before_the_decision(&f);
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let approval = registry
        .register(
            ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: "run-1",
                thread_id: Some("thread-1"),
                tool_name: "shell",
                call_id: "unseen",
                input: None,
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let pending = registry.get(approval.id()).unwrap();
    f.host
        .handle_command(
            Command::Approvals(ApprovalsCommand::DecideToolApproval(DecideToolApproval {
                approval_id: ApprovalId::new(&pending.id.value).unwrap(),
                core_epoch: InstanceEpoch(pending.id.core_epoch),
                approval_revision: Revision(pending.revision),
                decision: ApprovalDecision::Approve,
            })),
            common::web(),
        )
        .unwrap();
    (f, approval)
}

fn assert_listed_as_approved(f: &Fixture, approval: &sandbox::approval::PendingApproval) {
    let QueryReply::Approvals(ApprovalsReply::Approvals(page)) = f.query(Query::Approvals(
        ApprovalsQuery::ListApprovals(PendingQuery {
            thread: Some(ThreadId::new("thread-1").unwrap()),
            pending_only: false,
            page: PageRequest::default(),
        }),
    )) else {
        panic!("approvals")
    };
    let view = page
        .items
        .iter()
        .find(|view| view.id.as_str() == approval.id().value)
        .expect("the decided approval is listed");
    assert_eq!(
        view.state,
        workbench_protocol::views::ApprovalState::Approved
    );
    assert_eq!(
        view.decided_by.as_ref().unwrap().surface,
        workbench_protocol::envelope::Surface::Web
    );
}

// Given: a model task that has not run since an approval was requested
// When: it is approved and the approvals are listed before that task runs
// Then: the decision is listed
#[test]
fn a_decision_no_refresh_saw_pending_is_listed_by_the_next_query() {
    let (f, approval) = approved_before_any_refresh(64, |_| {});
    assert_listed_as_approved(&f, &approval);
}

// Given: a decided approval whose change the model task has not received
// When: enough further requests overflow that channel before the task runs
// Then: after the resync the decision is still listed
#[test]
fn a_decided_approval_survives_a_lag_of_the_approval_channel() {
    let mut sub = None;
    // The event bus holds all of it, so only the approval channel (256) overflows.
    let (f, approval) = approved_before_any_refresh(4096, |f| sub = Some(f.subscribe()));
    let mut sub = sub.unwrap();
    let registry = ApprovalRegistry::for_bus(&f.runtime.event_bus());
    let _others: Vec<_> = (0..300)
        .map(|call| {
            registry
                .register(
                    ApprovalRequest {
                        kind: sandbox::approval::ApprovalWaitKind::Prepared,
                        run_id: "run-1",
                        thread_id: None,
                        tool_name: "shell",
                        call_id: &format!("other-{call}"),
                        input: None,
                    },
                    Duration::from_secs(3600),
                )
                .unwrap()
        })
        .collect();
    f.rt.block_on(async {
        loop {
            let event = sub.recv().await.expect("a resync precedes the end");
            if matches!(
                event.event,
                UiEvent::Projection(ProjectionEvent::ResyncRequired { .. })
            ) {
                break;
            }
        }
    });
    assert_listed_as_approved(&f, &approval);
}
