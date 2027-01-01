//! Read adapters of the execution and lanes areas over a real runtime, SQLite
//! and lead thread: live and saved runs merge, a lane listing pages without
//! repeats, the lane ledger decides what is shown, and operations aimed at an
//! older revision, lead or run are refused without changing anything.
use crate::common;
use runtime::{AgentRuntime, Role, RunConfig, RunId};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use workbench_host::areas::{Areas, execution::ExecutionArea, lanes::LanesArea};
use workbench_host::projects::StaticProjects;
use workbench_host::{CommandHost, commands::CommandService};

fn areas(runtime: &AgentRuntime) -> Areas {
    Areas {
        execution: ExecutionArea::with_runtime(runtime.clone()),
        lanes: LanesArea::with_runtime(runtime.clone()),
        ..Areas::default()
    }
}
/// The command host of `runtime`, with the sidebar file the fixture wrote in `dir`.
fn host_for(runtime: &AgentRuntime, dir: &std::path::Path) -> CommandHost {
    let service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current());
    service.bind_lane_delivery();
    CommandHost::new(service)
        .with_lane_sidebar_path(
            dir.join("sidebar.json"),
            workbench_host::archive_grace::ArchiveGrace::immediate(),
        )
        .with_areas(areas(runtime))
}
use workbench_protocol::commands::{Command, CommandDisposition, StopRun};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::ids::{PageCursor, SessionId, ThreadId};
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::lane_management::{
    LaneManagementAction, LaneManagementOperationId, LaneManagementPolicy, LaneManagementRequest,
    ManageLane, ManagedLanePolicy,
};
use workbench_protocol::namespaces::execution::{
    RunDetail, RunDetailsQuery, RunLifecycle, RunRef, RunScope, RunSource,
};
use workbench_protocol::namespaces::lanes::{LaneStartState, ListLanes, ResumeLaneDeliveries};
use workbench_protocol::namespaces::{
    ExecutionCommand, ExecutionQuery, ExecutionReply, LanesCommand, LanesQuery, LanesReply,
};
use workbench_protocol::queries::{PageRequest, Query, QueryReply};
use workbench_protocol::views::Page;
use workbench_protocol::wire::Revision;

struct Fixture {
    dir: test_socket_dir::SplitDir,
    storage: storage::Storage,
    runtime: AgentRuntime,
    host: CommandHost,
    model: Arc<common::HeldModel>,
    lead: RunId,
    lanes: Vec<runtime::lanes::LaneOpened>,
}

fn brief(objective: &str) -> event_bus::LaneBrief {
    serde_json::from_value(json!({
        "objective": objective, "inputs": [], "deliverables": ["patch"],
        "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
        "report_policy": "attached"
    }))
    .unwrap()
}

impl Fixture {
    async fn new(lane_count: usize) -> Self {
        Self::build(lane_count, false, false).await
    }

    /// A fixture whose runs are numbered `run-1`, `run-2`, ... as in scripted tests.
    async fn sequential() -> Self {
        Self::build(0, true, false).await
    }

    async fn build(lane_count: usize, sequential: bool, manual_delivery: bool) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(event_bus::EventBus::new(256));
        let model = Arc::new(common::HeldModel::default());
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            model.clone(),
        )
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
        let runtime = if sequential {
            runtime.with_sequential_run_ids()
        } else {
            runtime
        };
        let lead = runtime
            .delegate_chat(
                "lead",
                Role::Orchestrator,
                "manage lanes".into(),
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    project_root: Some(dir.path().into()),
                    ..Default::default()
                },
            )
            .unwrap();
        model.reached.notified().await;
        let mut lanes = Vec::new();
        for n in 0..lane_count {
            let opened = runtime
                .open_lane(lead, &format!("open-{n}"), brief(&format!("objective {n}")))
                .unwrap();
            model.reached.notified().await;
            lanes.push(opened);
        }
        let mut threads = vec!["lead".to_owned()];
        threads.extend(lanes.iter().map(|lane| lane.thread_id.clone()));
        storage
            .handle()
            .upsert_threads_host(
                &threads
                    .iter()
                    .map(|id| storage::threads::ThreadUpsert {
                        thread_id: id.clone(),
                        project_id: Some("project-1".into()),
                        project_root: Some(dir.path().to_string_lossy().into_owned()),
                        ..Default::default()
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        std::fs::write(
            dir.path().join("sidebar.json"),
            r#"{"version":2,"families":[]}"#,
        )
        .unwrap();
        if manual_delivery {
            runtime.lane_delivery_test_control(true, None);
        }
        let host = host_for(&runtime, dir.path());
        Self {
            dir,
            storage,
            runtime,
            host,
            model,
            lead,
            lanes,
        }
    }

    // Keep queued notices pending: the delivery worker's startup scan can otherwise bind
    // the lead between a Stop's epoch read and its write, or claim the notices.
    async fn with_manual_delivery() -> Self {
        Self::build(0, false, true).await
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("host.db")).unwrap()
    }

    fn query(
        &self,
        query: Query,
    ) -> Result<QueryReply, workbench_protocol::errors::WorkbenchError> {
        self.host.handle_query(
            &SessionId::new("wire").unwrap(),
            &query,
            &workbench_host::provenance::local_desktop(),
        )
    }

    fn runs(
        &self,
        thread: &str,
        scope: RunScope,
        page: PageRequest,
    ) -> Result<Page<RunDetail>, workbench_protocol::errors::WorkbenchError> {
        match self.query(Query::Execution(ExecutionQuery::ListRunDetails(
            RunDetailsQuery {
                thread: ThreadId::new(thread).unwrap(),
                scope,
                page,
            },
        )))? {
            QueryReply::Execution(ExecutionReply::RunDetails(page)) => Ok(page),
            other => panic!("{other:?}"),
        }
    }

    fn lane_page(
        &self,
        policy: Option<ManagedLanePolicy>,
        page: PageRequest,
    ) -> workbench_protocol::namespaces::lanes::LanePage {
        match self
            .query(Query::Lanes(LanesQuery::ListLanes(ListLanes {
                lead_thread: ThreadId::new("lead").unwrap(),
                policy,
                detached: false,
                page,
            })))
            .unwrap()
        {
            QueryReply::Lanes(LanesReply::Lanes(page)) => page,
            other => panic!("{other:?}"),
        }
    }

    fn lane_detail(&self, lane: &str) -> workbench_protocol::namespaces::lanes::LaneDetail {
        match self
            .query(Query::Lanes(LanesQuery::GetLane {
                lane_id: LaneId::new(lane).unwrap(),
            }))
            .unwrap()
        {
            QueryReply::Lanes(LanesReply::Lane(detail)) => *detail,
            other => panic!("{other:?}"),
        }
    }

    fn manage(
        &self,
        lane: usize,
        id: &str,
        revision: u64,
        action: LaneManagementAction,
    ) -> Command {
        Command::Lanes(LanesCommand::ManageLane(ManageLane {
            request: LaneManagementRequest {
                operation_id: LaneManagementOperationId::new(id).unwrap(),
                lane_id: LaneId::new(&self.lanes[lane].lane_id).unwrap(),
                expected_management_revision: Revision(revision),
                action,
            },
            expected_family_revision: None,
        }))
    }

    fn resume(&self, lane: usize, revision: u64, lead: &str, root: &str) -> Command {
        Command::Lanes(LanesCommand::ResumeLaneDeliveries(ResumeLaneDeliveries {
            lane_id: LaneId::new(&self.lanes[lane].lane_id).unwrap(),
            expected_management_revision: Revision(revision),
            lead_thread_id: ThreadId::new(lead).unwrap(),
            expected_lead_root_run_id: workbench_protocol::ids::RunId::new(root).unwrap(),
        }))
    }

    async fn stop(&self) {
        for lane in &self.lanes {
            self.runtime.cancel(lane.root_run_id).unwrap();
            self.runtime.wait(lane.root_run_id).await.unwrap();
        }
        self.runtime.cancel(self.lead).unwrap();
        self.runtime.wait(self.lead).await.unwrap();
    }
}

fn page_request(limit: u32, cursor: Option<PageCursor>) -> PageRequest {
    PageRequest { cursor, limit }
}

#[path = "execution_teams_lanes/lead_attention.rs"]
mod lead_attention;
#[path = "execution_teams_lanes/record_issues.rs"]
mod record_issues;
#[path = "execution_teams_lanes/report_refs.rs"]
mod report_refs;

#[tokio::test]
async fn a_live_run_and_its_saved_record_are_one_run_and_history_outlives_the_runtime() {
    let f = Fixture::new(1).await;
    let lead = f.lead.to_string();
    let roots = f
        .runs("lead", RunScope::Roots, PageRequest::default())
        .unwrap();
    assert_eq!(roots.items.len(), 1, "live and saved are not listed twice");
    let live = &roots.items[0];
    assert_eq!(live.summary.id.as_str(), lead);
    assert_eq!(live.source, RunSource::Live);
    assert_eq!(live.lifecycle, RunLifecycle::Active);
    assert!(live.summary.parent_run.is_none());

    // The lane's root lives in its own thread and is a root there, not a child
    // of the lead's run.
    let lane_roots = f
        .runs(
            &f.lanes[0].thread_id,
            RunScope::Roots,
            PageRequest::default(),
        )
        .unwrap();
    assert_eq!(lane_roots.items.len(), 1);
    assert_eq!(
        lane_roots.items[0].summary.id.as_str(),
        f.lanes[0].root_run_id.to_string()
    );
    let children = f
        .runs(
            "lead",
            RunScope::Children {
                parent: live.summary.id.clone(),
            },
            PageRequest::default(),
        )
        .unwrap();
    assert!(children.items.is_empty());

    f.stop().await;
    // A second incarnation over the same store: nothing is live, the stopped
    // runs are still shown, once each, as history with a stop reason.
    let restored = common::runtime_on_store(f.dir.path(), &f.storage);
    let host = CommandHost::new(CommandService::new(
        restored.clone(),
        tokio::runtime::Handle::current(),
    ))
    .with_areas(areas(&restored));
    let session = SessionId::new("wire").unwrap();
    let QueryReply::Execution(ExecutionReply::RunDetails(after)) = host
        .handle_query(
            &session,
            &Query::Execution(ExecutionQuery::ListRunDetails(RunDetailsQuery {
                thread: ThreadId::new("lead").unwrap(),
                scope: RunScope::Roots,
                page: PageRequest::default(),
            })),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    else {
        panic!("run details expected");
    };
    assert_eq!(after.items.len(), 1);
    let saved = &after.items[0];
    assert_eq!(saved.summary.id.as_str(), lead);
    assert_eq!(saved.source, RunSource::HistoryOnly);
    assert!(
        matches!(
            saved.lifecycle,
            RunLifecycle::Terminal | RunLifecycle::Stopped
        ),
        "{saved:?}"
    );
    assert!(saved.terminal_reason.is_some());
    assert!(saved.model.is_none());
    let QueryReply::Execution(ExecutionReply::Run(one)) = host
        .handle_query(
            &session,
            &Query::Execution(ExecutionQuery::GetRun(RunRef {
                thread: ThreadId::new("lead").unwrap(),
                run: saved.summary.id.clone(),
            })),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    else {
        panic!("run expected");
    };
    assert_eq!(&*one, saved);
    let unknown = host
        .handle_query(
            &session,
            &Query::Execution(ExecutionQuery::GetRun(RunRef {
                thread: ThreadId::new("lead").unwrap(),
                run: workbench_protocol::ids::RunId::new("run-missing").unwrap(),
            })),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
}

#[test]
fn a_stop_names_one_thread_and_never_reaches_a_run_of_another() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // A Stop of a conversation is durable, so the runtime needs its store.
    let (runtime, _storage) = common::runtime_with_store(dir.path());
    let mut host = common::host_with_project(&rt, runtime, dir.path());
    let started: Vec<_> =
        ["thread-1", "thread-2"]
            .iter()
            .map(|thread| {
                host.handle_command(
                    Command::Conversation(
                        workbench_protocol::namespaces::ConversationCommand::SendChat(
                            common::send(thread, &format!("sub-{thread}"), "start"),
                        ),
                    ),
                    common::web(),
                )
                .unwrap()
                .run_id
                .expect("a started chat names its run")
            })
            .collect();
    let live = |host: &CommandHost| -> BTreeSet<String> {
        host.service()
            .runtime()
            .list_agents()
            .iter()
            .map(|agent| agent.run_id.to_string())
            .collect()
    };
    assert!(started.iter().all(|run| live(&host).contains(run.as_str())));

    // thread-1 is asked to stop a run of thread-2: refused, and nothing stops.
    let refused = host
        .handle_command(
            Command::Execution(ExecutionCommand::StopRun(StopRun {
                thread: ThreadId::new("thread-1").unwrap(),
                run: started[1].clone(),
            })),
            common::web(),
        )
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(started.iter().all(|run| live(&host).contains(run.as_str())));

    // Stopping thread-1 stops its own run and leaves thread-2's alone.
    host.handle_command(
        Command::Execution(ExecutionCommand::StopChat(
            workbench_protocol::commands::StopChat::root_only(
                ThreadId::new("thread-1").unwrap(),
                started[0].clone(),
            ),
        )),
        common::web(),
    )
    .unwrap();
    let first: runtime::RunId = started[0].as_str().parse().unwrap();
    let _ = rt.block_on(host.service().runtime().wait(first));
    let agents = host.service().runtime().list_agents();
    let phase_of = |run: &str| {
        agents
            .iter()
            .find(|agent| agent.run_id.to_string() == run)
            .map(|agent| agent.phase)
    };
    assert_eq!(
        phase_of(started[0].as_str()),
        Some(event_bus::AgentRunPhase::Stopped)
    );
    assert!(matches!(
        phase_of(started[1].as_str()),
        Some(event_bus::AgentRunPhase::Running | event_bus::AgentRunPhase::Pending)
    ));
}

fn stop_run(
    f: &mut Fixture,
    thread: &str,
    run: RunId,
) -> Result<workbench_protocol::commands::CommandReply, workbench_protocol::errors::WorkbenchError>
{
    f.host.handle_command(
        Command::Execution(ExecutionCommand::StopRun(StopRun {
            thread: ThreadId::new(thread).unwrap(),
            run: run_ref(&run),
        })),
        common::web(),
    )
}

fn is_live(f: &Fixture, run: RunId) -> bool {
    matches!(
        f.runtime.inspect_agent(run).unwrap().phase,
        event_bus::AgentRunPhase::Pending
            | event_bus::AgentRunPhase::Running
            | event_bus::AgentRunPhase::Waiting
    )
}

/// A worker under `root`, held in its model call.
async fn lane_worker(f: &Fixture, root: RunId) -> RunId {
    let worker = f
        .runtime
        .delegate_background_as_child(
            root,
            Role::Worker,
            "lane worker",
            RunConfig {
                project_root: Some(f.dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    f.model.reached.notified().await;
    worker
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_stop_reaches_a_live_run_under_an_unbound_lane_root_and_nothing_outside_it() {
    let mut f = Fixture::new(2).await;
    let (thread0, root0) = (f.lanes[0].thread_id.clone(), f.lanes[0].root_run_id);
    let (thread1, root1) = (f.lanes[1].thread_id.clone(), f.lanes[1].root_run_id);
    let worker0 = lane_worker(&f, root0).await;
    let worker1 = lane_worker(&f, root1).await;

    // A conversation of another project.
    let other_dir = tempfile::tempdir().unwrap();
    let other = f
        .runtime
        .delegate_chat(
            "elsewhere",
            Role::Orchestrator,
            "another project".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                project_root: Some(other_dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    f.model.reached.notified().await;
    f.storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "elsewhere".to_owned(),
            project_id: Some("project-2".into()),
            project_root: Some(other_dir.path().to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    f.host
        .service_mut()
        .bind_goal_context("elsewhere", "project-2", &other.to_string());

    assert_eq!(
        f.runtime.lane_continuation_root(&thread0).unwrap(),
        Some(root0)
    );
    for thread in [&thread0, &thread1] {
        assert!(f.host.service().bindings.root_of(thread).is_none());
    }

    let lead = f.lead;
    for (thread, run) in [
        (thread1.as_str(), worker0),
        ("lead", worker0),
        ("elsewhere", worker0),
        (thread0.as_str(), other),
        (thread0.as_str(), lead),
        // The root itself is not below itself; StopChat is what stops it.
        (thread0.as_str(), root0),
    ] {
        let refused = stop_run(&mut f, thread, run).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Conflict, "{thread} {run}");
    }
    for run in [worker0, worker1, other, lead, root0, root1] {
        assert!(is_live(&f, run), "{run}");
    }

    // A binding to another root is not bypassed by the lane ledger.
    f.host
        .service_mut()
        .bind_goal_context(&thread1, "project-1", &lead.to_string());
    let refused = stop_run(&mut f, &thread1, worker1).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(is_live(&f, worker1));

    // A stopped lane root still owns its live descendants.
    f.runtime.stop(root0, runtime::StopScope::SelfOnly).unwrap();
    assert_eq!(
        f.runtime.wait(root0).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert!(is_live(&f, worker0));
    assert_eq!(
        f.runtime.lane_continuation_root(&thread0).unwrap(),
        Some(root0)
    );

    stop_run(&mut f, &thread0, worker0).unwrap();
    assert_eq!(
        f.runtime.wait(worker0).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    for run in [worker1, other, lead, root1] {
        assert!(is_live(&f, run), "{run}");
    }
    assert!(f.host.service().bindings.root_of(&thread0).is_none());

    // The Stop can be repeated once the run is no longer live, by the same caller only.
    stop_run(&mut f, &thread0, worker0).unwrap();
    for thread in [thread1.as_str(), "lead"] {
        let refused = stop_run(&mut f, thread, worker0).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Conflict, "{thread}");
    }

    for run in [worker1, other, root1, lead] {
        let _ = f.runtime.cancel(run);
    }
}

#[tokio::test]
async fn the_lane_listing_pages_without_repeats_and_follows_the_ledger() {
    let mut f = Fixture::new(3).await;
    let first = f.lane_page(None, page_request(2, None));
    assert_eq!(first.items.len(), 2);
    let cursor = first.next_cursor.clone().expect("a second page follows");
    let second = f.lane_page(None, page_request(2, Some(cursor)));
    assert_eq!(second.items.len(), 1);
    assert!(second.next_cursor.is_none());
    let seen: BTreeSet<_> = first
        .items
        .iter()
        .chain(&second.items)
        .map(|lane| lane.lane_id.as_str().to_owned())
        .collect();
    let expected: BTreeSet<_> = f.lanes.iter().map(|lane| lane.lane_id.clone()).collect();
    assert_eq!(seen, expected, "every lane exactly once");
    assert_eq!(first.snapshot_revision, second.snapshot_revision);

    // A cursor belongs to its own query: another policy filter refuses it.
    let mismatched = f
        .query(Query::Lanes(LanesQuery::ListLanes(ListLanes {
            lead_thread: ThreadId::new("lead").unwrap(),
            policy: Some(ManagedLanePolicy::Summary),
            detached: false,
            page: page_request(2, first.next_cursor.clone()),
        })))
        .unwrap_err();
    assert_eq!(mismatched.code, ErrorCode::Conflict);

    // Policy comes from the ledger: a summary lane is listed under Summary only.
    let target = f.lanes[0].lane_id.clone();
    let reply = f
        .host
        .handle_command(
            f.manage(
                0,
                "policy-1",
                1,
                LaneManagementAction::SetPolicy {
                    policy: ManagedLanePolicy::Summary,
                },
            ),
            common::web(),
        )
        .unwrap();
    assert_eq!(reply.disposition, CommandDisposition::Accepted);
    let summary_only = f.lane_page(Some(ManagedLanePolicy::Summary), PageRequest::default());
    assert_eq!(summary_only.items.len(), 1);
    assert_eq!(summary_only.items[0].lane_id.as_str(), target);
    assert_eq!(summary_only.items[0].policy, LaneManagementPolicy::Summary);
    assert_eq!(
        f.lane_page(Some(ManagedLanePolicy::Attached), PageRequest::default())
            .items
            .len(),
        2
    );

    // Detaching removes the lane from the lead's listing, yet the lane can still
    // be read (with its detached revision) and an older revision is refused.
    let stale = f
        .host
        .handle_command(
            f.manage(0, "stale-detach", 1, LaneManagementAction::Detach),
            common::web(),
        )
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRevision);
    f.host
        .handle_command(
            f.manage(0, "detach", 2, LaneManagementAction::Detach),
            common::web(),
        )
        .unwrap();
    let remaining = f.lane_page(None, PageRequest::default());
    assert_eq!(remaining.items.len(), 2);
    assert!(
        remaining
            .items
            .iter()
            .all(|lane| lane.lane_id.as_str() != target)
    );
    let detail = f.lane_detail(&target);
    let QueryReply::Lanes(LanesReply::Lanes(detached)) = f
        .query(Query::Lanes(LanesQuery::ListLanes(ListLanes {
            lead_thread: ThreadId::new("lead").unwrap(),
            policy: None,
            detached: true,
            page: PageRequest::default(),
        })))
        .unwrap()
    else {
        panic!("lanes expected");
    };
    assert_eq!(
        detached
            .items
            .iter()
            .map(|lane| lane.lane_id.as_str())
            .collect::<Vec<_>>(),
        [target.as_str()],
        "the detached lane is found again from the thread it was opened from"
    );
    assert_eq!(detail.summary.policy, LaneManagementPolicy::Detached);
    assert_eq!(detail.summary.start, LaneStartState::Started);
    assert!(detail.detached_since_management_revision.is_some());
    assert!(detail.summary.lead_thread_id.is_none());

    let missing = f
        .query(Query::Lanes(LanesQuery::GetLane {
            lane_id: LaneId::new("lane-missing").unwrap(),
        }))
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
    f.stop().await;
}

#[tokio::test]
async fn a_held_delivery_is_resumed_only_for_the_current_revision_lead_and_root() {
    let mut f = Fixture::new(1).await;
    let lead_root = f.lead.to_string();
    let revision = f
        .lane_detail(&f.lanes[0].lane_id)
        .summary
        .management_revision
        .0;

    // An agent cannot resume deliveries: it is a human action.
    let agent = f
        .host
        .handle_command(
            f.resume(0, revision, "lead", &lead_root),
            Provenance::agent(workbench_protocol::ids::RunId::new(lead_root.clone()).unwrap()),
        )
        .unwrap_err();
    assert_eq!(agent.code, ErrorCode::PermissionDenied);
    // An older management revision, another lead and another root run are
    // refused, each without resuming anything.
    let stale = f
        .host
        .handle_command(f.resume(0, revision + 1, "lead", &lead_root), common::web())
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRevision);
    let other_lead = f
        .host
        .handle_command(
            f.resume(0, revision, "someone-else", &lead_root),
            common::web(),
        )
        .unwrap_err();
    assert_eq!(other_lead.code, ErrorCode::PermissionDenied);
    let other_root = f
        .host
        .handle_command(
            f.resume(0, revision, "lead", &f.lanes[0].root_run_id.to_string()),
            common::web(),
        )
        .unwrap_err();
    assert!(matches!(
        other_root.code,
        ErrorCode::StaleRevision | ErrorCode::Conflict
    ));
    // A detached lane has no current lead to resume for.
    f.host
        .handle_command(
            f.manage(0, "detach", revision, LaneManagementAction::Detach),
            common::web(),
        )
        .unwrap();
    let detached = f
        .host
        .handle_command(f.resume(0, revision + 1, "lead", &lead_root), common::web())
        .unwrap_err();
    assert_eq!(detached.code, ErrorCode::PermissionDenied);
    // The lead keeps running through all of it.
    assert!(f.runtime.list_agents().iter().any(|a| a.run_id == f.lead));
    let _ = &f.model;
    f.stop().await;
}

#[tokio::test]
async fn a_stopped_lead_keeps_its_lanes_and_a_resume_does_not_restart_it() {
    let mut f = Fixture::new(1).await;
    let lead_root = f.lead.to_string();
    let revision = f
        .lane_detail(&f.lanes[0].lane_id)
        .summary
        .management_revision
        .0;
    f.runtime.cancel(f.lead).unwrap();
    let _ = f.runtime.wait(f.lead).await;

    // The ledger, not the lead's liveness, decides what is managed.
    let page = f.lane_page(None, PageRequest::default());
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].policy, LaneManagementPolicy::Attached);
    // Naming the lead's current root run is accepted, and it is only a delivery
    // of held notices: the stopped lead is not started again by it.
    let reply = f
        .host
        .handle_command(f.resume(0, revision, "lead", &lead_root), common::web())
        .unwrap();
    assert_eq!(reply.disposition, CommandDisposition::Accepted);
    assert!(
        f.runtime
            .list_agents()
            .iter()
            .filter(|agent| agent.run_id == f.lead)
            .all(|agent| matches!(
                agent.phase,
                event_bus::AgentRunPhase::Stopped
                    | event_bus::AgentRunPhase::Done
                    | event_bus::AgentRunPhase::Error
            ))
    );
    assert_eq!(f.lane_page(None, PageRequest::default()).items, page.items);
    f.runtime.cancel(f.lanes[0].root_run_id).unwrap();
    let _ = f.runtime.wait(f.lanes[0].root_run_id).await;
}

fn run_ref(id: &RunId) -> workbench_protocol::ids::RunId {
    workbench_protocol::ids::RunId::new(id.to_string()).unwrap()
}

#[tokio::test]
async fn a_run_that_only_belongs_to_the_thread_cannot_resume_deliveries_of_its_successor() {
    let mut f = Fixture::new(1).await;
    let old_root = f.lead;
    let revision = f
        .lane_detail(&f.lanes[0].lane_id)
        .summary
        .management_revision
        .0;
    let destination = || {
        f.runtime
            .with_storage_reader(|db| db.lane_delivery_destination("lead"))
            .unwrap()
            .unwrap()
    };

    // The lead's conversation moves on to a new root in the same thread; the old root is
    // still a saved run of it.
    f.runtime.cancel(old_root).unwrap();
    let _ = f.runtime.wait(old_root).await;
    let new_root = f
        .runtime
        .delegate_chat(
            "lead",
            Role::Orchestrator,
            "carry on".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                project_root: Some(f.dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    f.model.reached.notified().await;
    assert_ne!(new_root, old_root);

    let before = destination();
    let refused = f
        .host
        .handle_command(
            f.resume(0, revision, "lead", &old_root.to_string()),
            common::web(),
        )
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::StaleRevision);
    assert_eq!(destination(), before, "nothing was rebound");

    let accepted = f
        .host
        .handle_command(
            f.resume(0, revision, "lead", &new_root.to_string()),
            common::web(),
        )
        .unwrap();
    assert_eq!(accepted.disposition, CommandDisposition::Accepted);
    for run in [f.lanes[0].root_run_id, new_root] {
        f.runtime.cancel(run).unwrap();
        let _ = f.runtime.wait(run).await;
    }
}

#[tokio::test]
async fn children_of_a_lead_page_across_the_boundary_and_a_stopped_child_stays_as_history() {
    let f = Fixture::new(0).await;
    let mut children = Vec::new();
    for n in 0..3 {
        children.push(
            f.runtime
                .delegate_background_as_child(
                    f.lead,
                    Role::Worker,
                    format!("child task {n}"),
                    RunConfig {
                        project_root: Some(f.dir.path().into()),
                        ..Default::default()
                    },
                )
                .unwrap(),
        );
        f.model.reached.notified().await;
    }
    let scope = RunScope::Children {
        parent: run_ref(&f.lead),
    };
    let first = f
        .runs("lead", scope.clone(), page_request(2, None))
        .unwrap();
    assert_eq!(first.items.len(), 2);
    let cursor = first.next_cursor.clone().expect("a second page follows");
    let second = f
        .runs("lead", scope.clone(), page_request(2, Some(cursor)))
        .unwrap();
    assert_eq!(second.items.len(), 1);
    assert!(second.next_cursor.is_none());
    let seen: BTreeSet<_> = first
        .items
        .iter()
        .chain(&second.items)
        .map(|run| run.summary.id.as_str().to_owned())
        .collect();
    let expected: BTreeSet<_> = children.iter().map(ToString::to_string).collect();
    assert_eq!(seen, expected, "every child exactly once");
    let ordered: Vec<_> = first
        .items
        .iter()
        .chain(&second.items)
        .map(|run| run.summary.id.as_str().to_owned())
        .collect();
    let expected_order: Vec<_> = children.iter().rev().map(ToString::to_string).collect();
    assert_eq!(
        ordered, expected_order,
        "newest children come first across pages"
    );
    assert!(
        first
            .items
            .iter()
            .chain(&second.items)
            .all(
                |run| run.summary.parent_run.as_ref() == Some(&run_ref(&f.lead))
                    && run.lifecycle == RunLifecycle::Active
            )
    );

    // One child ends: it is still listed once, now as a run that is no longer active, and
    // the others are untouched.
    f.runtime.cancel(children[0]).unwrap();
    let _ = f.runtime.wait(children[0]).await;
    let after = f.runs("lead", scope, PageRequest::default()).unwrap().items;
    assert_eq!(after.len(), 3);
    for run in &after {
        let ended = run.summary.id.as_str() == children[0].to_string();
        assert_eq!(run.lifecycle != RunLifecycle::Active, ended, "{run:?}");
    }
    let history = after
        .iter()
        .find(|run| run.summary.id.as_str() == children[0].to_string())
        .unwrap();
    assert!(history.terminal_reason.is_some());
    let QueryReply::Execution(ExecutionReply::Run(one)) = f
        .query(Query::Execution(ExecutionQuery::GetRun(RunRef {
            thread: ThreadId::new("lead").unwrap(),
            run: history.summary.id.clone(),
        })))
        .unwrap()
    else {
        panic!("run expected");
    };
    assert_eq!(&*one, history);
    for run in &children[1..] {
        f.runtime.cancel(*run).unwrap();
        let _ = f.runtime.wait(*run).await;
    }
    f.runtime.cancel(f.lead).unwrap();
    let _ = f.runtime.wait(f.lead).await;
}

#[tokio::test]
async fn children_with_sequential_ids_page_newest_first_across_a_digit_boundary() {
    let f = Fixture::sequential().await;
    assert_eq!(f.lead.to_string(), "run-1");
    for n in 0..10 {
        f.runtime
            .delegate_background_as_child(
                f.lead,
                Role::Worker,
                format!("child task {n}"),
                RunConfig {
                    project_root: Some(f.dir.path().into()),
                    ..Default::default()
                },
            )
            .unwrap();
        f.model.reached.notified().await;
    }
    let scope = RunScope::Children {
        parent: run_ref(&f.lead),
    };
    let mut listed = Vec::new();
    let mut cursor = None;
    loop {
        let page = f
            .runs("lead", scope.clone(), page_request(4, cursor))
            .unwrap();
        assert!(page.items.len() <= 4);
        listed.push(
            page.items
                .iter()
                .map(|run| run.summary.id.as_str().to_owned())
                .collect::<Vec<_>>(),
        );
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(
        listed,
        [
            vec!["run-11", "run-10", "run-9", "run-8"],
            vec!["run-7", "run-6", "run-5", "run-4"],
            vec!["run-3", "run-2"],
        ]
    );
    f.runtime.cancel(f.lead).unwrap();
    let _ = f.runtime.wait(f.lead).await;
}
#[tokio::test]
async fn a_stopped_lead_holds_its_notices_and_is_resumed_only_after_it_was_continued() {
    let mut f = Fixture::new(1).await;
    let lead_root = f.lead.to_string();
    let revision = f
        .lane_detail(&f.lanes[0].lane_id)
        .summary
        .management_revision
        .0;
    assert!(!f.lane_detail(&f.lanes[0].lane_id).delivery.held);

    f.runtime
        .stop(f.lead, runtime::StopScope::SelfOnly)
        .unwrap();
    let _ = f.runtime.wait(f.lead).await;
    assert!(f.lane_detail(&f.lanes[0].lane_id).delivery.held);
    // The button is refused while the stop stands, and the notices stay held.
    let refused = f
        .host
        .handle_command(f.resume(0, revision, "lead", &lead_root), common::web())
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(f.lane_detail(&f.lanes[0].lane_id).delivery.held);

    // The operator continues the lead: its conversation gets a new root, and that clears the
    // stop, so the held notices are free. The stopped root stays refused.
    let continued = f
        .runtime
        .delegate_chat(
            "lead",
            Role::Orchestrator,
            "continue".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                project_root: Some(f.dir.path().into()),
                ..Default::default()
            },
        )
        .unwrap();
    f.model.reached.notified().await;
    f.runtime
        .explicitly_resume_lane_delivery(continued)
        .unwrap();
    assert!(!f.lane_detail(&f.lanes[0].lane_id).delivery.held);
    let old_root = f
        .host
        .handle_command(f.resume(0, revision, "lead", &lead_root), common::web())
        .unwrap_err();
    assert_eq!(old_root.code, ErrorCode::Conflict);
    let resumed = f
        .host
        .handle_command(
            f.resume(0, revision, "lead", &continued.to_string()),
            common::web(),
        )
        .unwrap();
    assert_eq!(resumed.disposition, CommandDisposition::Accepted);
    for run in [f.lanes[0].root_run_id, continued] {
        f.runtime.cancel(run).unwrap();
        let _ = f.runtime.wait(run).await;
    }
}

#[tokio::test]
async fn detached_lanes_page_past_the_first_page_and_ignore_the_policy_filter() {
    // One more than a default page: the last lane is only reachable with the cursor.
    let count = workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize + 1;
    let mut f = Fixture::new(count).await;
    for lane in 0..count {
        f.host
            .handle_command(
                f.manage(
                    lane,
                    &format!("detach-{lane}"),
                    1,
                    LaneManagementAction::Detach,
                ),
                common::web(),
            )
            .unwrap();
    }
    assert!(f.lane_page(None, PageRequest::default()).items.is_empty());
    let detached = |policy, page| match f
        .query(Query::Lanes(LanesQuery::ListLanes(ListLanes {
            lead_thread: ThreadId::new("lead").unwrap(),
            policy,
            detached: true,
            page,
        })))
        .unwrap()
    {
        QueryReply::Lanes(LanesReply::Lanes(page)) => page,
        other => panic!("{other:?}"),
    };
    // The policy filter of a managed list does not apply to detached lanes.
    let first = detached(Some(ManagedLanePolicy::Summary), PageRequest::default());
    assert_eq!(first.items.len(), count - 1);
    let cursor = first.next_cursor.clone().expect("a second page follows");
    let second = detached(
        Some(ManagedLanePolicy::Summary),
        page_request(workbench_protocol::limits::DEFAULT_PAGE_SIZE, Some(cursor)),
    );
    assert_eq!(second.items.len(), 1);
    assert!(second.next_cursor.is_none());
    let seen: BTreeSet<_> = first
        .items
        .iter()
        .chain(&second.items)
        .map(|lane| lane.lane_id.as_str().to_owned())
        .collect();
    let expected: BTreeSet<_> = f.lanes.iter().map(|lane| lane.lane_id.clone()).collect();
    assert_eq!(
        seen, expected,
        "every detached lane exactly once across the pages"
    );
    f.stop().await;
}

/// A restarted host announced nothing yet: the leads it starts from are the persisted lanes',
/// and the first change that moves a lane away names the lead it left.
#[tokio::test(flavor = "multi_thread")]
async fn the_leads_a_restarted_host_starts_from_are_the_persisted_lanes_and_the_first_change_names_the_one_left()
 {
    let f = Fixture::new(2).await;
    let mut leads = workbench_host::areas::lanes::announced_leads(&f.runtime);
    let expected: std::collections::BTreeMap<String, ThreadId> = f
        .lanes
        .iter()
        .map(|lane| (lane.lane_id.clone(), ThreadId::new("lead").unwrap()))
        .collect();
    assert_eq!(leads, expected);

    // The ledger already names another lead when the first event is read.
    let mut moved = f.lane_page(None, page_request(2, None)).items[0].clone();
    moved.lead_thread_id = Some(ThreadId::new("lead-b").unwrap());
    let mut also_for = Vec::new();
    workbench_host::areas::lanes::tell_leads(
        &mut leads,
        &moved,
        moved.lead_thread_id.clone(),
        &mut also_for,
    );
    assert_eq!(also_for, [ThreadId::new("lead").unwrap()]);
}

/// The lane views show a refusal's notice as the lane's report until a human's explicit chat
/// continuation used it up; then they show no latest report, and the history still has it.
#[tokio::test(flavor = "multi_thread")]
async fn the_lane_views_stop_showing_a_resume_notice_a_human_continuation_used_up() {
    use storage::lane_delivery::{
        LaneDeliveryOwner, LaneDestinationAction, LaneRecoveryFailureKind, LaneRecoveryReportTarget,
    };
    let f = Fixture::new(1).await;
    let lane = &f.lanes[0];
    let handle = f.storage.handle();
    let owner = LaneDeliveryOwner {
        root_run_id: lane.root_run_id.to_string(),
        generation: 1,
    };
    let current = handle
        .lane_delivery_destination(lane.thread_id.clone())
        .unwrap();
    let epoch = handle
        .bind_lane_delivery_destination(
            lane.thread_id.clone(),
            current.map_or(0, |d| d.epoch),
            owner.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let mut attempt = handle
        .prepare_lane_destination_recovery(
            lane.thread_id.clone(),
            epoch,
            owner.clone(),
            "notice".into(),
        )
        .unwrap();
    let record = handle.lane(&lane.lane_id).unwrap().unwrap();
    attempt.report_target = Some(LaneRecoveryReportTarget {
        lane_id: record.lane_id,
        management_revision: record.management_revision,
        generation: record.generation,
        report_seq: record.latest_report_seq,
    });
    handle
        .record_lane_destination_recovery_failure_of(
            attempt,
            50,
            LaneRecoveryFailureKind::ActivatedClaimRequiresChatResume,
        )
        .unwrap();
    let summary = || f.lane_page(None, PageRequest::default()).items.remove(0);
    assert_eq!(
        summary().latest_report_status,
        Some(workbench_protocol::namespaces::lanes::LaneReportStatus::Failed)
    );
    assert!(f.lane_detail(&lane.lane_id).latest_report.is_some());
    let epoch = handle
        .lane_delivery_destination(lane.thread_id.clone())
        .unwrap()
        .unwrap()
        .epoch;
    handle
        .bind_lane_delivery_destination(
            lane.thread_id.clone(),
            epoch,
            owner,
            LaneDestinationAction::ExplicitChatContinuation,
        )
        .unwrap();
    assert_eq!(summary().latest_report_status, None);
    assert!(f.lane_detail(&lane.lane_id).latest_report.is_none());
    assert!(
        handle
            .lane_reports(&lane.lane_id, 0, 50)
            .unwrap()
            .reports
            .iter()
            .any(|r| r.reason_code.as_deref() == Some("activated_claim_requires_chat_resume")),
        "the history keeps the notice"
    );
    f.stop().await;
}

/// A well-formed value of the wrong type: it does not decode as any reference.
const MISMATCH: &str = r#"[{"kind":"pull_request","repo":"o/n","number":"7"}]"#;

/// One lane whose latest report no longer decodes must not take the other lanes of its lead out
/// of the listing, the paging, the detail or the `LaneChanged` events (#1899): that lane alone is
/// shown as unreadable, which is not "no report yet".
#[tokio::test(flavor = "multi_thread")]
async fn one_undecodable_latest_report_keeps_the_other_lanes_listed_announced_and_readable() {
    for damage in ["not json", MISMATCH] {
        keeps_the_other_lanes(damage).await;
    }
}

async fn keeps_the_other_lanes(damage: &str) {
    use event_bus::{DiagnosticEvent, DiagnosticSeverity, EventKind, LedgerEvent};
    let f = Fixture::new(3).await;
    let ids: Vec<String> = f.lanes.iter().map(|lane| lane.lane_id.clone()).collect();
    f.storage
        .handle()
        .append_lane_report(
            &ids[0],
            1,
            serde_json::from_value(
                json!({"status": "working", "summary": "going", "producer": "lane_agent"}),
            )
            .unwrap(),
            50,
        )
        .unwrap();
    let broken = &ids[1];
    // A later row that does not decode becomes the lane's latest (reports are immutable).
    rusqlite::Connection::open(f.dir.path().join("host.db"))
        .unwrap()
        .execute_batch(&format!(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
                 summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
             SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'working','s',\
                 '{damage}',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='{broken}';
             UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='{broken}';"
        ))
        .unwrap();

    // The listing keeps every lane; only the broken one is unreadable, and only it lacks a status.
    let page = f.lane_page(None, PageRequest::default());
    assert_eq!(page.items.len(), 3);
    let shown = |page: &workbench_protocol::namespaces::lanes::LanePage, id: &str| {
        page.items
            .iter()
            .find(|lane| lane.lane_id.as_str() == id)
            .cloned()
            .unwrap()
    };
    let bad = shown(&page, broken);
    assert!(bad.latest_report_unreadable);
    assert_eq!(bad.latest_report_status, None);
    let working = shown(&page, &ids[0]);
    assert_eq!(
        working.latest_report_status,
        Some(workbench_protocol::namespaces::lanes::LaneReportStatus::Working)
    );
    let silent = shown(&page, &ids[2]);
    assert_eq!(silent.latest_report_status, None);
    for healthy in [&working, &silent] {
        assert!(!healthy.latest_report_unreadable);
        assert!(
            serde_json::to_value(healthy)
                .unwrap()
                .get("latest_report_unreadable")
                .is_none(),
            "a readable lane's wire form does not change"
        );
    }

    // Paging reaches all three lanes.
    let mut seen = BTreeSet::new();
    let mut cursor = None;
    loop {
        let one = f.lane_page(None, page_request(1, cursor));
        seen.extend(
            one.items
                .iter()
                .map(|lane| lane.lane_id.as_str().to_owned()),
        );
        cursor = one.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, ids.iter().cloned().collect::<BTreeSet<_>>());

    // The detail of the broken lane opens, with no report and no readiness.
    let detail = f.lane_detail(broken);
    assert!(detail.summary.latest_report_unreadable);
    assert!(detail.latest_report.is_none() && detail.ready.is_none());
    assert!(f.lane_detail(&ids[0]).latest_report.is_some());

    // A delivery change of the lead names every one of its lanes, the broken one marked.
    let delivery = EventKind::Diagnostic(DiagnosticEvent {
        source: "lane_delivery".into(),
        severity: DiagnosticSeverity::Info,
        code: "changed".into(),
        detail: String::new(),
        run_id: None,
        thread_id: Some("lead".into()),
        call_id: None,
    });
    let changed = workbench_host::areas::lanes::changed_summaries(&f.runtime, &delivery);
    assert_eq!(changed.len(), 3);
    let flagged: Vec<_> = changed
        .iter()
        .filter(|(lane, _)| lane.latest_report_unreadable)
        .map(|(lane, _)| lane.lane_id.as_str())
        .collect();
    assert_eq!(flagged, [broken.as_str()]);

    // A report event of the broken lane itself is announced, marked.
    let appended = EventKind::Ledger(LedgerEvent::LaneReportAppended {
        lane_id: broken.clone(),
        thread_id: f.lanes[1].thread_id.clone(),
        run_id: None,
        report_seq: 1,
        status: event_bus::lane::LaneStatus::Working,
        needs_human: false,
    });
    let changed = workbench_host::areas::lanes::changed_summaries(&f.runtime, &appended);
    assert_eq!(changed.len(), 1);
    assert!(changed[0].0.latest_report_unreadable);
    f.stop().await;
}

#[derive(Clone, Default)]
struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}
impl Logs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

fn capture_logs() -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

/// An id the secret check refuses: a lane carrying it that cannot be read is never named.
fn secret_shaped() -> String {
    format!("sk-{}", "abcdefghijklmnopqrstuvwxyz0123456789")
}

/// Runs `sql` on the stored reports the way another build's rows would differ: the immutability
/// trigger is dropped and restored in the same transaction, never left off.
fn damage_in_place(dir: &std::path::Path, sql: &str) {
    let mut conn = rusqlite::Connection::open(dir.join("host.db")).unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='lane_reports_immutable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER lane_reports_immutable")
        .unwrap();
    tx.execute_batch(sql).unwrap();
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
}

fn report_input(
    summary: &str,
    refs: serde_json::Value,
    question_refs: &[String],
) -> event_bus::LaneReportInput {
    serde_json::from_value(json!({
        "status": "working", "summary": summary, "producer": "lane_agent",
        "artifact_refs": refs, "question_refs": question_refs,
    }))
    .unwrap()
}

/// A summary longer than the view shows is stored whole and cut on a character boundary.
#[tokio::test(flavor = "multi_thread")]
async fn the_lane_detail_cuts_a_long_japanese_summary_that_is_stored_whole() {
    let f = Fixture::new(1).await;
    let lane = f.lanes[0].lane_id.clone();
    let summary = "あ".repeat(700);
    assert_eq!(summary.len(), 2100);
    f.storage
        .handle()
        .append_lane_report(&lane, 1, report_input(&summary, json!([]), &[]), 10)
        .unwrap();
    let detail = f.lane_detail(&lane);
    let shown = &detail.latest_report.as_ref().unwrap().summary;
    assert_eq!(*shown, "あ".repeat(341));
    assert_eq!(detail.validate().map_err(|e| format!("{e:?}")), Ok(()));
    let stored = f.storage.handle().lane_report(&lane, 1).unwrap().unwrap();
    assert_eq!(stored.summary, summary);
}

/// An earlier build's string references are shown as `text`, and typed ones as their own kind.
#[tokio::test(flavor = "multi_thread")]
async fn the_lane_detail_shows_typed_references_and_an_earlier_builds_strings_as_text() {
    use workbench_protocol::namespaces::lanes::LaneReportRefView as View;
    let f = Fixture::new(1).await;
    let lane = f.lanes[0].lane_id.clone();
    f.storage
        .handle()
        .append_lane_report(
            &lane,
            1,
            report_input(
                "typed",
                json!([
                    {"kind": "pull_request", "repo": "turtton/evorch", "number": 1930},
                    {"kind": "path", "path": "out/report.html"},
                ]),
                &[],
            ),
            10,
        )
        .unwrap();
    let typed = f.lane_detail(&lane).latest_report.unwrap().artifact_refs;
    let resolutions: Vec<_> = typed.iter().map(|r| r.resolution.clone()).collect();
    let claims: Vec<_> = typed.into_iter().map(|r| r.claim).collect();
    assert_eq!(
        claims,
        [
            View::PullRequest {
                repo: "turtton/evorch".into(),
                number: 1930
            },
            View::Path {
                path: "out/report.html".into()
            },
        ]
    );
    // The lane thread holds no link to it; a path is only shown.
    let unlinked = workbench_protocol::RefResolution::Unavailable {
        reason: workbench_protocol::RefUnavailableReason::Unlinked,
    };
    assert_eq!(resolutions, [Some(unlinked), None]);
    f.storage
        .handle()
        .append_lane_report(&lane, 1, report_input("later", json!([]), &[]), 20)
        .unwrap();
    damage_in_place(
        f.dir.path(),
        &format!(
            "UPDATE lane_reports SET artifact_refs_json = '[\"artifact:one\",\"https://example.test/pull/1\"]' \
             WHERE lane_id = '{lane}' AND report_seq = 2"
        ),
    );
    let legacy = f.lane_detail(&lane).latest_report.unwrap().artifact_refs;
    assert!(legacy.iter().all(|r| r.resolution.is_none()));
    let legacy: Vec<_> = legacy.into_iter().map(|r| r.claim).collect();
    assert_eq!(
        legacy,
        [
            View::Text {
                text: "artifact:one".into()
            },
            View::Text {
                text: "https://example.test/pull/1".into()
            },
        ]
    );
    let wire = serde_json::to_value(&legacy).unwrap();
    assert_eq!(wire[0], json!({"kind": "text", "text": "artifact:one"}));
    f.stop().await;
}

/// A lane's reports that no longer decode are counted once each in the context of the group its
/// questions form, the readable ones stay, and the group is still answered after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_group_with_unreadable_reports_shows_the_rest_and_is_answered_after_a_restart() {
    use workbench_protocol::commands::{AnswerUserQuestionGroup, QuestionGroupAnswer};
    use workbench_protocol::ids::{QuestionGroupId, QuestionId};
    use workbench_protocol::namespaces::QuestionGroupContextQuery;
    use workbench_protocol::namespaces::{QuestionsCommand, QuestionsQuery, QuestionsReply};
    use workbench_protocol::queries::PendingQuery;
    use workbench_protocol::views::QuestionTarget;

    let mut f = Fixture::new(1).await;
    let lane = f.lanes[0].lane_id.clone();
    let root = f.lanes[0].root_run_id;
    let revision = f.lane_detail(&lane).summary.management_revision.0;
    let append = |seq: i64, question_refs: &[String]| {
        f.storage
            .handle()
            .append_lane_report(
                &lane,
                revision,
                report_input(
                    &format!("report {seq}"),
                    json!([{"kind": "path", "path": format!("out/{seq}.txt")}]),
                    question_refs,
                ),
                // Reports before the questions are asked, then reports after them.
                if seq <= 3 { seq } else { i64::MAX - 10 + seq },
            )
            .unwrap();
    };
    for seq in 1..=3 {
        append(seq, &[]);
    }
    let prompts = (0..2)
        .map(|index| event_bus::QuestionPrompt {
            heading: format!("Topic {index}"),
            body: format!("Which choice {index}?"),
            options: Vec::new(),
            blocking: true,
        })
        .collect();
    let questions = match f
        .runtime
        .request_user_questions(root, "Decide together".into(), prompts)
        .unwrap()
    {
        storage::lane_delivery::LaneQuestionCreated::Created(questions) => questions,
        storage::lane_delivery::LaneQuestionCreated::CapacityBlocked(_) => panic!("capacity"),
    };
    let group = questions[0].group_id.clone();
    let asked = [questions[0].id.clone()];
    for seq in 4..=6 {
        append(seq, if seq == 6 { &asked } else { &[] });
    }

    f.host
        .handle_command(
            f.manage(0, "detach", revision, LaneManagementAction::Detach),
            common::web(),
        )
        .unwrap();
    let pending = |host: &CommandHost| match host
        .handle_query(
            &SessionId::new("wire").unwrap(),
            &Query::Questions(QuestionsQuery::ListQuestions(PendingQuery {
                thread: None,
                pending_only: true,
                page: PageRequest::default(),
            })),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Questions(QuestionsReply::Questions(page)) => page.items,
        other => panic!("{other:?}"),
    };
    damage_in_place(
        f.dir.path(),
        &format!(
            "UPDATE lane_reports SET artifact_refs_json = '[\"artifact:one\"]' WHERE lane_id='{lane}' AND report_seq=2;
             UPDATE lane_reports SET artifact_refs_json = '{MISMATCH}' WHERE lane_id='{lane}' AND report_seq IN (3,6);
             UPDATE lane_reports SET question_refs_json = 'not json' WHERE lane_id='{lane}' AND report_seq=5;"
        ),
    );

    let Fixture {
        dir,
        storage,
        runtime,
        host,
        model,
        lead,
        lanes,
    } = f;
    for lane in &lanes {
        runtime.cancel(lane.root_run_id).unwrap();
        runtime.wait(lane.root_run_id).await.unwrap();
    }
    runtime.cancel(lead).unwrap();
    runtime.wait(lead).await.unwrap();
    drop(host);
    drop(runtime);
    drop(model);
    drop(storage);
    let (runtime, _model, _storage) = common::runtime_with_held_model(dir.path());
    let mut projects = StaticProjects::default();
    projects.insert(&common::project(), dir.path().to_path_buf());
    let mut host = host_for(&runtime, dir.path()).with_projects(projects);

    let after = pending(&host);
    assert_eq!(
        after.len(),
        2,
        "the group is still pending after the restart"
    );
    assert!(
        after.iter().all(|view| view.target == QuestionTarget::User),
        "the detach routed the lane's questions to the user"
    );
    let context = match host
        .handle_query(
            &SessionId::new("wire").unwrap(),
            &Query::Questions(QuestionsQuery::GetQuestionGroupContext(
                QuestionGroupContextQuery {
                    thread: after[0].requester.thread.clone(),
                    group_id: QuestionGroupId::new(group.clone()).unwrap(),
                },
            )),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Questions(QuestionsReply::GroupContext(context)) => context,
        other => panic!("{other:?}"),
    };
    let seqs: BTreeSet<u64> = context.reports.iter().map(|r| r.seq.0).collect();
    assert_eq!(seqs, BTreeSet::from([1, 2, 4]));
    assert_eq!(context.unreadable_reports, 3);

    let answers = after
        .iter()
        .map(|view| QuestionGroupAnswer {
            question_id: QuestionId::new(view.id.as_str()).unwrap(),
            question_revision: view.routing_revision,
            answer: "go ahead".into(),
        })
        .collect();
    let accepted = host
        .handle_command(
            Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(
                AnswerUserQuestionGroup {
                    thread: after[0].requester.thread.clone(),
                    group_id: QuestionGroupId::new(group).unwrap(),
                    answers,
                },
            )),
            common::web(),
        )
        .unwrap();
    assert_eq!(accepted.disposition, CommandDisposition::Accepted);
    assert!(
        pending(&host).is_empty(),
        "the answered group is no longer pending"
    );
    // The lane's latest report is the unreadable #6: shown as such, not as an error.
    match host
        .handle_query(
            &SessionId::new("wire").unwrap(),
            &Query::Lanes(LanesQuery::GetLane {
                lane_id: LaneId::new(&lane).unwrap(),
            }),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Lanes(LanesReply::Lane(detail)) => {
            assert!(detail.summary.latest_report_unreadable);
            assert!(detail.latest_report.is_none());
        }
        other => panic!("{other:?}"),
    }
}

/// A lane row that does not decode is named in the reply's warning, not listed, and does not
/// fail the listing of the lead's other lanes (#2002).
mod unreadable_rows {
    use super::*;
    use workbench_protocol::namespaces::lanes::LanePage;

    impl Fixture {
        fn break_brief(&self, lane_id: &str, text: &str) {
            rusqlite::Connection::open(self.dir.path().join("host.db"))
                .unwrap()
                .execute(
                    "UPDATE lanes SET brief_json = ?2 WHERE lane_id = ?1",
                    rusqlite::params![lane_id, text],
                )
                .unwrap();
        }

        fn detached_page(&self) -> LanePage {
            match self
                .query(Query::Lanes(LanesQuery::ListLanes(ListLanes {
                    lead_thread: ThreadId::new("lead").unwrap(),
                    policy: None,
                    detached: true,
                    page: PageRequest::default(),
                })))
                .unwrap()
            {
                QueryReply::Lanes(LanesReply::Lanes(page)) => page,
                other => panic!("{other:?}"),
            }
        }
    }

    fn named(page: &LanePage) -> Vec<String> {
        page.unreadable_lanes
            .iter()
            .flat_map(|warning| warning.lane_ids.iter().map(|id| id.as_str().to_owned()))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_stop_is_refused_and_reaches_nothing_when_the_lane_ledger_cannot_be_read() {
        let mut f = Fixture::new(1).await;
        let (thread, root) = (f.lanes[0].thread_id.clone(), f.lanes[0].root_run_id);
        let worker = lane_worker(&f, root).await;
        assert!(f.host.service().bindings.root_of(&thread).is_none());
        assert!(is_live(&f, worker));
        f.break_brief(&f.lanes[0].lane_id, "not json");
        assert!(matches!(
            f.runtime.lane_continuation_root(&thread),
            Err(error) if error.code != "lane_starting"
        ));

        let refused = stop_run(&mut f, &thread, worker).unwrap_err();

        assert_eq!(refused.code, ErrorCode::Internal, "{refused:?}");
        assert!(is_live(&f, worker));
        assert!(!f.runtime.graceful_stop_requested(worker));
        // A run that is already stopping needs the ledger all the same.
        f.runtime
            .stop(worker, runtime::StopScope::SelfOnly)
            .unwrap();
        let refused = stop_run(&mut f, &thread, worker).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Internal, "{refused:?}");
        // Not `Fixture::stop`: the broken ledger is not what that teardown is about.
        for run in [worker, root, f.lead] {
            let _ = f.runtime.cancel(run);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_managed_list_names_the_lane_it_cannot_read_on_every_page() {
        let f = Fixture::new(3).await;
        let broken = f.lanes[1].lane_id.clone();
        f.break_brief(&broken, "not json");

        let page = f.lane_page(None, PageRequest::default());
        assert_eq!(page.items.len(), 2);
        assert!(
            page.items
                .iter()
                .all(|lane| lane.lane_id.as_str() != broken)
        );
        assert_eq!(named(&page), [broken.as_str()]);
        assert_eq!(page.unreadable_lanes.as_ref().unwrap().omitted, 0);

        let first = f.lane_page(None, page_request(1, None));
        let second = f.lane_page(None, page_request(1, first.next_cursor.clone()));
        assert_eq!(first.items.len() + second.items.len(), 2);
        assert_eq!(named(&first), [broken.as_str()]);
        assert_eq!(named(&second), [broken.as_str()]);
        f.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_delivery_change_still_announces_the_lanes_that_can_be_read() {
        use event_bus::{DiagnosticEvent, DiagnosticSeverity, EventKind};
        let f = Fixture::new(2).await;
        f.break_brief(&f.lanes[0].lane_id, "not json");
        let delivery = EventKind::Diagnostic(DiagnosticEvent {
            source: "lane_delivery".into(),
            severity: DiagnosticSeverity::Info,
            code: "changed".into(),
            detail: String::new(),
            run_id: None,
            thread_id: Some("lead".into()),
            call_id: None,
        });

        let changed = workbench_host::areas::lanes::changed_summaries(&f.runtime, &delivery);

        let announced: Vec<_> = changed
            .iter()
            .map(|(lane, _)| lane.lane_id.as_str())
            .collect();
        assert_eq!(announced, [f.lanes[1].lane_id.as_str()]);
        f.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_detached_list_names_the_detached_lane_it_cannot_read() {
        let mut f = Fixture::new(2).await;
        for (n, revision) in [(0, 1), (1, 1)] {
            f.host
                .handle_command(
                    f.manage(
                        n,
                        &format!("detach-{n}"),
                        revision,
                        LaneManagementAction::Detach,
                    ),
                    common::web(),
                )
                .unwrap();
        }
        let broken = f.lanes[0].lane_id.clone();
        f.break_brief(&broken, "not json");

        let page = f.detached_page();
        assert_eq!(page.items.len(), 1);
        assert_eq!(named(&page), [broken]);
        f.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_list_of_readable_lanes_has_no_warning_and_no_new_key() {
        let f = Fixture::new(2).await;
        let page = f.lane_page(None, PageRequest::default());
        assert_eq!(page.items.len(), 2);
        assert!(page.unreadable_lanes.is_none());
        let wire = serde_json::to_value(QueryReply::Lanes(LanesReply::Lanes(page))).unwrap();
        assert!(wire.to_string().find("unreadable_lanes").is_none());
        f.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_list_of_only_unreadable_lanes_is_an_empty_page_with_the_warning() {
        let f = Fixture::new(2).await;
        for lane in &f.lanes {
            f.break_brief(&lane.lane_id, "not json");
        }
        let page = f.lane_page(None, PageRequest::default());
        assert!(page.items.is_empty());
        assert_eq!(named(&page).len(), 2);
        f.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_secret_shaped_lane_id_is_counted_and_neither_the_reply_nor_the_log_shows_it() {
        // With only one dispatcher, tracing-core can cache Interest::never if another
        // test reaches the same warning first without a subscriber. Keep a second
        // dispatcher alive so registration considers our thread-local subscriber too.
        let _unscoped = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let (logs, _guard) = capture_logs();
        let f = Fixture::new(2).await;
        let broken = f.lanes[0].lane_id.clone();
        f.break_brief(&broken, &format!("not json {}", secret_shaped()));
        f.storage
            .handle()
            .create_lane(storage::lanes::NewLane {
                lane_id: secret_shaped(),
                thread_id: "secret-thread".into(),
                origin_thread_id: "lead".into(),
                origin_run_id: f.lead.to_string(),
                creation_key: "secret-call".into(),
                brief: serde_json::from_value(json!({
                    "objective": "o", "inputs": [], "deliverables": ["patch"],
                    "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
                    "report_policy": "attached"
                }))
                .unwrap(),
                start_seed: String::new(),
                project_id: None,
                project_root: None,
                title: None,
                at_ns: 1,
            })
            .unwrap();
        f.break_brief(&secret_shaped(), "not json");

        let page = f.lane_page(None, PageRequest::default());
        assert_eq!(named(&page), [broken]);
        assert_eq!(page.unreadable_lanes.as_ref().unwrap().omitted, 1);
        assert!(
            !serde_json::to_string(&page)
                .unwrap()
                .contains(&secret_shaped())
        );
        let logged = logs.text();
        let line = logged
            .lines()
            .find(|line| line.contains("lanes could not be read"))
            .expect("the warning is logged, so the capture works");
        assert!(!logged.contains(&secret_shaped()));
        assert!(!line.contains("lead="), "the line names no lead: {line}");
        f.stop().await;
    }
}

/// A lane's question group at every `ask_user` limit reaches the client views whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_question_group_at_the_limits_is_shown_whole() {
    use workbench_protocol::namespaces::{QuestionsQuery, QuestionsReply};
    use workbench_protocol::queries::PendingQuery;

    let mut f = Fixture::new(1).await;
    let lane = f.lanes[0].lane_id.clone();
    let revision = f.lane_detail(&lane).summary.management_revision.0;
    let text = |bytes: usize| "あ".repeat(bytes / 3) + &"a".repeat(bytes % 3);
    let (title, heading, body, option) = (text(4096), text(128), text(4096), text(256));
    let prompt = event_bus::QuestionPrompt {
        heading: heading.clone(),
        body: body.clone(),
        options: vec![option.clone(); 3],
        blocking: true,
    };
    f.runtime
        .request_user_questions(f.lanes[0].root_run_id, title.clone(), vec![prompt; 5])
        .unwrap();

    // Detaching the lane routes its questions to the person.
    f.host
        .handle_command(
            f.manage(0, "detach", revision, LaneManagementAction::Detach),
            common::web(),
        )
        .unwrap();

    let mut projects = StaticProjects::default();
    projects.insert(&common::project(), f.dir.path().to_path_buf());
    let host = host_for(&f.runtime, f.dir.path()).with_projects(projects);
    let page = match host
        .handle_query(
            &SessionId::new("wire").unwrap(),
            &Query::Questions(QuestionsQuery::ListQuestions(PendingQuery {
                thread: None,
                pending_only: true,
                page: PageRequest::default(),
            })),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Questions(QuestionsReply::Questions(page)) => page,
        other => panic!("{other:?}"),
    };
    assert_eq!(page.items.len(), 5);
    for view in &page.items {
        assert_eq!(view.group.title, title);
        assert_eq!(view.heading, heading);
        assert_eq!(view.body, body);
        assert_eq!(view.options, vec![option.clone(); 3]);
    }
    f.stop().await;
}
