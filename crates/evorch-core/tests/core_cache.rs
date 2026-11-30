//! Real Unix client -> host -> routing -> HTTP provider. Cache usage comes from
//! the fixture's input-derived cache, and wire prefix assertions are independent.
#[path = "../shared-test-support/tool_body_retention_cache.rs"]
mod tool_body_retention;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use workbench_protocol::namespaces::{
    ApprovalsCommand, ApprovalsEvent, ConversationCommand, ConversationEvent, ConversationQuery,
    ExecutionQuery, ExecutionReply, LanesQuery, LanesReply, QuestionsCommand, QuestionsQuery,
    QuestionsReply,
    execution::{RunDetailsQuery, RunScope},
    lanes::ListLanes,
    teams::TeamsQuery,
};

use event_bus::{EventBus, EventKind, ProviderEvent};
use evorch_core::{backend::HostBackend, instance::Instance, unix};
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_host::areas::{Areas, execution::ExecutionArea, lanes::LanesArea, teams::TeamsArea};
use workbench_host::{CommandHost, commands::CommandService, projects::StaticProjects};
use workbench_protocol::{commands::*, envelope::*, events::*, handshake::*, ids::*, queries::*};
use workbench_web::{WebServer, WebServerConfig};

fn send(thread: &str, submission: &str, text: &str) -> Command {
    Command::Conversation(ConversationCommand::SendChat(SendChat {
        project: ProjectId::new("project").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new(submission).unwrap(),
        composer_role: ComposerRole::Worker,
        text: text.into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
    }))
}

/// Read-only queries a screen sends to show runs, the team board and lanes. They are
/// asked between two turns: the next provider request must still extend the first.
fn display_queries() -> Vec<Query> {
    let thread = ThreadId::new("thread").unwrap();
    vec![
        Query::Execution(ExecutionQuery::ListRunDetails(RunDetailsQuery {
            thread: thread.clone(),
            scope: RunScope::Roots,
            page: Default::default(),
        })),
        Query::Execution(ExecutionQuery::GetThreadExecution(ThreadTarget {
            thread: thread.clone(),
        })),
        Query::Teams(TeamsQuery::GetTeam(ThreadTarget {
            thread: thread.clone(),
        })),
        Query::Teams(TeamsQuery::ListTeamTasks(ThreadQuery {
            thread: thread.clone(),
            page: Default::default(),
        })),
        Query::Lanes(LanesQuery::ListLanes(ListLanes {
            lead_thread: thread.clone(),
            policy: None,
            detached: false,
            page: Default::default(),
        })),
        Query::Teams(TeamsQuery::GetTeamTask(
            workbench_protocol::namespaces::teams::TeamTaskRef {
                thread,
                task_id: "task-claimed".into(),
            },
        )),
        Query::Lanes(LanesQuery::GetLane {
            lane_id: workbench_protocol::lane_attention::LaneId::new(DISPLAY_LANE).unwrap(),
        }),
    ]
}

/// A lane stored in the ledger but never started, so reading it makes no provider request.
const DISPLAY_LANE: &str = "lane-display";

async fn turn(events: &mut event_bus::EventReceiver, run: runtime::RunId) {
    loop {
        let event = events.recv().await.unwrap();
        match event.kind {
            EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted { run_id, .. })
                if run_id == run.to_string() =>
            {
                return;
            }
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: event_bus::AgentRunPhase::Error,
                reason,
                ..
            }) if run_id == run.to_string() => panic!("run failed: {reason:?}"),
            _ => (),
        }
    }
}

async fn sse_event(response: &mut reqwest::Response, buffer: &mut Vec<u8>) -> EventEnvelope {
    loop {
        if let Some(end) = buffer.windows(2).position(|w| w == b"\n\n") {
            let frame: Vec<_> = buffer.drain(..end + 2).collect();
            for line in std::str::from_utf8(&frame).unwrap().lines() {
                if let Some(data) = line.strip_prefix("data:")
                    && let Ok(event) = serde_json::from_str(data.trim())
                {
                    return event;
                }
            }
        } else {
            buffer.extend_from_slice(&response.chunk().await.unwrap().expect("SSE ended"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unix_and_web_preserve_model_prefix_and_deliver_unmasked_output() {
    let dir = test_socket_dir::SplitDir::new();
    let secret = format!("sk-proj-{}", "A".repeat(64));
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::text_stream("first", "mock-model", ["hello"]),
            ScriptedResponse::text_stream("second", "mock-model", ["continued"]),
        ],
        vec!["mock-model".into()],
    );
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "EVORCH_TEST_KEY"
models = ["mock-model"]
default_model = "mock-model"
[[routing.routes.worker]]
profile = "local"
[compaction]
context_window_tokens = 1000000
"#,
            mock.base_url()
        ),
    )
    .unwrap();
    let config = config::Config::load(&config::LoadOptions {
        user_config_dir: Some(dir.path().into()),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(4096));
    let mut observed = bus.subscribe();
    let mut turns = bus.subscribe();
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("events.db"),
        ..Default::default()
    };
    let store = storage::Storage::open(storage_config.clone()).unwrap();
    let pricing = Arc::new(RwLock::new(recorder::pricing::UsagePricing::new(
        config.providers.clone(),
        None,
    )));
    let mut bridge = OwnedStorageBridge::spawn(
        bus.clone(),
        store,
        |h| StorageBridge::new(h, "core-test").with_usage_ledger(pricing),
        Duration::from_secs(3600),
    )
    .unwrap();
    let runtime = runtime::compose_runtime(runtime::RuntimeComposition {
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(tools::ToolExecutor::new(bus.clone())),
        credential_store: Arc::new(
            sandbox::credential::FileCredentialStore::open(dir.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(routing::MapEnv::from_iter([(
            "EVORCH_TEST_KEY",
            "offline-test-key",
        )])),
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().into()),
        model_source: runtime::ModelSource::Configured,
        workspace: None,
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, bridge.handle()).unwrap());
    let mut sidebar = workspace_state::SidebarState::default();
    sidebar
        .add_project(
            workspace_state::ProjectId::new("project"),
            "cache-test",
            dir.path(),
        )
        .unwrap();
    sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    let sidebar_path = dir.path().join("sidebar.json");
    std::fs::write(&sidebar_path, serde_json::to_vec(&sidebar).unwrap()).unwrap();
    let service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current())
        .with_event_bus(bus.clone())
        .with_team_writer(bridge.handle())
        .with_sidebar_path(sidebar_path);
    let mut projects = StaticProjects::default();
    projects.insert(&ProjectId::new("project").unwrap(), dir.path().into());
    let areas = Areas {
        execution: ExecutionArea::with_runtime(runtime.clone()),
        teams: TeamsArea::with_runtime(runtime.clone()),
        lanes: LanesArea::with_runtime(runtime.clone()),
        ..Areas::default()
    };
    let host = Arc::new(Mutex::new(
        CommandHost::new(service)
            .with_projects(projects)
            .with_areas(areas),
    ));
    let instance = Instance::acquire(
        &evorch_core::instance::LaunchGuard::acquire(
            &evorch_core::instance::ConfigIdentity::new(&dir.path().join("config")).unwrap(),
        )
        .unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let backend = Arc::new(HostBackend::new(host, instance.identity.clone()));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let socket_backend = backend.clone();
    let socket_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        unix::connection(stream, socket_backend, stopped)
            .await
            .unwrap();
    });
    let build = BuildInfo {
        name: "test".into(),
        version: "1".into(),
        revision: None,
    };
    let client = WorkbenchClient::connect(
        UnixTransport::connect(&instance.socket).await.unwrap(),
        ClientConfig::new(ClientId::new("desktop-test").unwrap(), build),
    )
    .await
    .unwrap();
    let mut subscription = client
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap();
    let reply = client
        .command(send("thread", "one", "first prompt"))
        .await
        .unwrap();
    let run: runtime::RunId = reply.run_id.unwrap().as_str().parse().unwrap();
    turn(&mut turns, run).await;
    bridge.flush().unwrap();
    let query = Query::Conversation(ConversationQuery::ReadCommittedHistory(
        ReadCommittedHistory {
            direction: workbench_protocol::queries::HistoryDirection::Forward,
            thread: ThreadId::new("thread").unwrap(),
            run: None,
            page: Default::default(),
        },
    ));
    // The thread's team board as a coordinator saved it (a claim included), so the team reads
    // below return real tasks. Only a store write: no provider request is made.
    bridge
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_id: Some("project".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    let board = runtime::team::TeamBoard::durable(bridge.handle(), "project:thread".into());
    for id in ["task-ready", "task-claimed"] {
        board
            .enqueue(runtime::team::TaskSpec {
                id: id.into(),
                paths: vec![format!("src/{id}.rs").into()],
            })
            .unwrap();
    }
    board.claim("task-claimed", "worker-1", 1).unwrap();
    bridge
        .handle()
        .create_lane(storage::lanes::NewLane {
            lane_id: DISPLAY_LANE.into(),
            thread_id: "thread-lane-display".into(),
            origin_thread_id: "thread".into(),
            origin_run_id: run.to_string(),
            creation_key: "open-display".into(),
            brief: serde_json::from_value(serde_json::json!({
                "objective": "display", "inputs": [], "deliverables": ["patch"],
                "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
                "report_policy": "attached"
            }))
            .unwrap(),
            start_seed: "{}".into(),
            project_id: Some("project".into()),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            title: None,
            at_ns: 1,
        })
        .unwrap();
    let display = display_queries();
    let QueryReply::Execution(ExecutionReply::RunDetails(runs)) =
        client.query(display[0].clone()).await.unwrap()
    else {
        panic!("run details reply")
    };
    assert_eq!(runs.items.len(), 1, "the thread's one root run is listed");
    // The thread has one root run, a saved team board and a stored lane that has not started
    // (a started lane would add provider requests of its own): every read must succeed with
    // what exists, or the prefix check below would only prove that failing queries leave it
    // alone.
    let QueryReply::Execution(ExecutionReply::ThreadExecution(execution)) =
        client.query(display[1].clone()).await.unwrap()
    else {
        panic!("thread execution reply")
    };
    assert_eq!(execution.root_run, Some(runs.items[0].summary.id.clone()));
    let QueryReply::Teams(workbench_protocol::namespaces::teams::TeamsReply::Team(team)) =
        client.query(display[2].clone()).await.unwrap()
    else {
        panic!("team reply")
    };
    assert_eq!((team.ready, team.claimed, team.complete), (1, 1, 0));
    let QueryReply::Teams(workbench_protocol::namespaces::teams::TeamsReply::Tasks(tasks)) =
        client.query(display[3].clone()).await.unwrap()
    else {
        panic!("team tasks reply")
    };
    assert_eq!(
        tasks
            .items
            .iter()
            .map(|task| task.task_id.as_str())
            .collect::<Vec<_>>(),
        ["task-claimed", "task-ready"],
        "the saved board's tasks are listed"
    );
    assert_eq!(tasks.items[0].owner.as_deref(), Some("worker-1"));
    let QueryReply::Lanes(LanesReply::Lanes(lanes)) =
        client.query(display[4].clone()).await.unwrap()
    else {
        panic!("lanes reply")
    };
    assert_eq!(
        lanes
            .items
            .iter()
            .map(|lane| lane.lane_id.as_str())
            .collect::<Vec<_>>(),
        [DISPLAY_LANE],
        "the stored lane is listed"
    );
    let QueryReply::Teams(workbench_protocol::namespaces::teams::TeamsReply::Task(task)) =
        client.query(display[5].clone()).await.unwrap()
    else {
        panic!("team task reply")
    };
    assert_eq!(
        (task.task_id.as_str(), task.owner.as_deref()),
        ("task-claimed", Some("worker-1"))
    );
    let QueryReply::Lanes(LanesReply::Lane(lane_detail)) =
        client.query(display[6].clone()).await.unwrap()
    else {
        panic!("lane detail reply")
    };
    assert_eq!(lane_detail.summary.lane_id.as_str(), DISPLAY_LANE);
    let QueryReply::Execution(ExecutionReply::Run(run_detail)) = client
        .query(Query::Execution(ExecutionQuery::GetRun(
            workbench_protocol::namespaces::execution::RunRef {
                thread: ThreadId::new("thread").unwrap(),
                run: runs.items[0].summary.id.clone(),
            },
        )))
        .await
        .unwrap()
    else {
        panic!("run reply")
    };
    assert_eq!(*run_detail, runs.items[0]);
    let history = client.query(query.clone()).await.unwrap();
    let serialized = serde_json::to_string(&history).unwrap();
    assert!(serialized.contains("hello"));
    loop {
        let event = subscription.next().await.unwrap();
        if let UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) = &event.event
            && serde_json::to_string(message).unwrap().contains("hello")
        {
            break;
        }
    }
    let web = WebServer::start(
        WebServerConfig {
            enabled: true,
            bind: ([127, 0, 0, 1], 0).into(),
            ..Default::default()
        },
        backend.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    let http = reqwest::Client::new();
    let root = format!("http://{}", web.local_addr());
    assert!(
        http.get(format!("{root}/api/v1/health"))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    for (n, query) in display.iter().enumerate() {
        let response = http
            .post(format!("{root}/api/v1/request"))
            .header("Origin", &root)
            .json(&RequestEnvelope {
                request_id: RequestId::new(format!("web-display-{n}")).unwrap(),
                session_id: SessionId::new("web-test").unwrap(),
                body: RequestBody::Query(query.clone()),
            })
            .send()
            .await
            .unwrap();
        let _: ReplyEnvelope = response.json().await.unwrap();
    }
    let request = RequestEnvelope {
        request_id: RequestId::new("web-two").unwrap(),
        session_id: SessionId::new("web-test").unwrap(),
        body: RequestBody::Command(send("thread", "two", "second prompt")),
    };
    let response = http
        .post(format!("{root}/api/v1/request"))
        .header("Origin", &root)
        .json(&request)
        .send()
        .await
        .unwrap();
    let response: ReplyEnvelope = response.json().await.unwrap();
    assert!(
        matches!(response.result, ReplyResult::Success(_)),
        "{response:?}"
    );
    turn(&mut turns, run).await;
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path.contains("completions"))
        .collect();
    assert_eq!(requests.len(), 2);
    assert_append_only(CacheProtocol::OpenAi, &requests[0].body, &requests[1].body).unwrap();
    let usage: Vec<_> = observed
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((input_tokens, cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), 2);
    assert_eq!(usage[0].1, 0);
    assert!(usage[0].0 > 0 && usage[1].1 >= usage[0].0);

    mock.enqueue([
        ScriptedResponse::tool_call(
            "ask",
            "mock-model",
            0,
            "ask",
            "ask_user",
            [
                serde_json::json!({"questions":[{"title":"Which format?", "blocking":false}]})
                    .to_string(),
            ],
        ),
        ScriptedResponse::text_stream("waiting", "mock-model", ["Awaiting format"]),
        ScriptedResponse::text_stream("answered", "mock-model", ["Applied JSON"]),
    ]);
    client
        .command(send("thread", "three", "Ask me about the format"))
        .await
        .unwrap();
    turn(&mut turns, run).await;
    let QueryReply::Questions(QuestionsReply::Questions(questions)) = client
        .query(Query::Questions(QuestionsQuery::ListQuestions(
            PendingQuery {
                thread: Some(ThreadId::new("thread").unwrap()),
                pending_only: true,
                page: Default::default(),
            },
        )))
        .await
        .unwrap()
    else {
        panic!("questions reply")
    };
    let question = &questions.items[0];
    let response: ReplyEnvelope = http
        .post(format!("{root}/api/v1/request"))
        .header("Origin", &root)
        .json(&RequestEnvelope {
            request_id: RequestId::new("web-answer").unwrap(),
            session_id: SessionId::new("web-test").unwrap(),
            body: RequestBody::Command(Command::Questions(QuestionsCommand::AnswerUserQuestion(
                AnswerUserQuestion {
                    thread: ThreadId::new("thread").unwrap(),
                    question_id: question.id.clone(),
                    question_revision: question.revision,
                    answer: "JSON".into(),
                },
            ))),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        matches!(response.result, ReplyResult::Success(_)),
        "{response:?}"
    );
    turn(&mut turns, run).await;
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path.contains("completions"))
        .collect();
    assert_eq!(requests.len(), 5);
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0].body, &pair[1].body).unwrap();
    }
    let more_usage: Vec<_> = observed
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((input_tokens, cache_read_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(more_usage.len(), 3);
    let all_usage = [usage, more_usage].concat();
    for pair in all_usage.windows(2) {
        assert!(pair[1].1 >= pair[0].0);
    }

    // Both clients are the owner's own, so a diagnostic reaches them with its
    // original text over Unix and over Web alike. The approval summary is
    // masked inside workbench-host before the backend sees it; that masking is
    // not part of the client output boundary and stays.
    let Command::Conversation(ConversationCommand::SendChat(mut unknown)) =
        send("unknown", "unknown-sub", "do not run")
    else {
        unreachable!()
    };
    unknown.project = ProjectId::new(&secret).unwrap();
    let response = http
        .post(format!("{root}/api/v1/request"))
        .header("Origin", &root)
        .json(&RequestEnvelope {
            request_id: RequestId::new("web-diagnostic").unwrap(),
            session_id: SessionId::new("web-test").unwrap(),
            body: RequestBody::Command(Command::Conversation(ConversationCommand::SendChat(
                unknown.clone(),
            ))),
        })
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains(&secret), "{response}");
    let diagnostic = client
        .command(Command::Conversation(ConversationCommand::SendChat(
            unknown,
        )))
        .await
        .unwrap_err();
    assert!(
        format!("{diagnostic:?}").contains(&secret),
        "{diagnostic:?}"
    );
    let registry = backend.projection.approval_registry();
    let mut sse = http
        .get(format!("{root}/api/v1/events?scope=all"))
        .send()
        .await
        .unwrap();
    assert!(sse.status().is_success());
    let mut buffer = Vec::new();
    let pending = registry
        .register(
            sandbox::approval::ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: &run.to_string(),
                thread_id: Some("thread"),
                tool_name: "shell",
                call_id: "call",
                input: Some(serde_json::json!({"credential": secret})),
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    loop {
        let event = subscription.next().await.unwrap();
        if let UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) = &event.event {
            assert!(!approval.summary.contains(&secret));
            client
                .command(Command::Approvals(ApprovalsCommand::DecideToolApproval(
                    DecideToolApproval {
                        approval_id: approval.id.clone(),
                        core_epoch: approval.core_epoch,
                        approval_revision: approval.revision,
                        decision: ApprovalDecision::Deny,
                    },
                )))
                .await
                .unwrap();
            break;
        }
    }
    assert_eq!(
        pending.wait().await,
        sandbox::approval::ApprovalOutcome::Denied
    );
    loop {
        if let UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) =
            sse_event(&mut sse, &mut buffer).await.event
        {
            assert!(!approval.summary.contains(&secret));
            break;
        }
    }
    let pending = registry
        .register(
            sandbox::approval::ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: &run.to_string(),
                thread_id: Some("thread"),
                tool_name: "shell",
                call_id: "web-call",
                input: None,
            },
            Duration::from_secs(3600),
        )
        .unwrap();
    let approval = loop {
        if let UiEvent::Approvals(ApprovalsEvent::ApprovalChanged { approval }) =
            sse_event(&mut sse, &mut buffer).await.event
            && approval.id.as_str() == pending.id().value.as_str()
        {
            break approval;
        }
    };
    let reply: ReplyEnvelope = http
        .post(format!("{root}/api/v1/request"))
        .header("Origin", &root)
        .json(&RequestEnvelope {
            request_id: RequestId::new("web-approval").unwrap(),
            session_id: SessionId::new("web-test").unwrap(),
            body: RequestBody::Command(Command::Approvals(ApprovalsCommand::DecideToolApproval(
                DecideToolApproval {
                    approval_id: approval.id,
                    core_epoch: approval.core_epoch,
                    approval_revision: approval.revision,
                    decision: ApprovalDecision::Deny,
                },
            ))),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(matches!(reply.result, ReplyResult::Success(_)), "{reply:?}");
    assert_eq!(
        pending.wait().await,
        sandbox::approval::ApprovalOutcome::Denied
    );
    drop(sse);

    stop.send(true).unwrap();
    socket_task.await.unwrap();
    backend.close();
    web.shutdown().await.unwrap();
    runtime.stop(run, runtime::StopScope::Subtree).unwrap();
    runtime.wait(run).await.unwrap();
    bridge.flush().unwrap();
    bridge.shutdown();
}
