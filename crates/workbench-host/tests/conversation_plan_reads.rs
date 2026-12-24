//! Read-only workbench plan contract over the real durable projection.
mod common;
use event_bus::{ConversationPlanEvent, EventKind, PlanTaskStatus};
use storage::conversation_plan::{PlanOperation, PlanUpdate, TaskRef};
use workbench_host::areas::execution::ExecutionArea;
use workbench_protocol::{
    commands::ThreadTarget,
    errors::ErrorCode,
    ids::ThreadId,
    namespaces::execution::plan::*,
    namespaces::{ExecutionEvent, ExecutionQuery, ExecutionReply},
    queries::{Query, QueryReply},
    wire::Revision,
};
struct Fixture {
    _dir: tempfile::TempDir,
    db: storage::Storage,
    area: ExecutionArea,
    bus: std::sync::Arc<event_bus::EventBus>,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("plan.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        let runtime = common::runtime()
            .with_run_store(runtime::RunStore::open(&config, db.handle()).unwrap());
        let bus = runtime.event_bus();
        let area = ExecutionArea::with_runtime(runtime);
        Self {
            _dir: dir,
            db,
            area,
            bus,
        }
    }
    fn query(
        &self,
        q: ExecutionQuery,
    ) -> Result<ExecutionReply, workbench_protocol::WorkbenchError> {
        let QueryReply::Execution(reply) = self.area.query(&Query::Execution(q.clone()), &q)?
        else {
            panic!("wrong namespace")
        };
        reply.validate(&Default::default()).unwrap();
        let json = serde_json::to_string(&reply).unwrap();
        let back: ExecutionReply = serde_json::from_str(&json).unwrap();
        assert_eq!(back, reply);
        Ok(reply)
    }
    fn update(&self, rev: u64, ops: Vec<PlanOperation>) -> storage::conversation_plan::PlanApplied {
        self.db
            .handle()
            .update_conversation_plan(PlanUpdate {
                thread_id: "thread".into(),
                expected_revision: rev,
                source_run_id: Some("root".into()),
                operations: ops,
            })
            .unwrap()
    }
}
fn target() -> ThreadTarget {
    ThreadTarget {
        thread: ThreadId::new("thread").unwrap(),
    }
}
fn add(name: &str) -> PlanOperation {
    PlanOperation::Add {
        client_ref: name.into(),
        parent: None,
        position: None,
        title: name.into(),
        description: Some("detail".into()),
        weight: None,
        status: Some(PlanTaskStatus::InProgress),
    }
}
fn tree(cursor: Option<String>) -> ExecutionQuery {
    ExecutionQuery::ReadConversationPlanTree(PlanTreeQuery {
        thread: target().thread,
        cursor,
        limit: Some(1),
    })
}
fn summary(f: &Fixture) -> PlanSummary {
    let ExecutionReply::ConversationPlan(p) = f
        .query(ExecutionQuery::GetConversationPlan(target()))
        .unwrap()
    else {
        panic!()
    };
    *p
}
#[test]
fn summary_and_history_forward_the_committed_event_time() {
    let f = Fixture::new();
    assert_eq!(summary(&f).updated_at_unix_ms, None);
    let applied = f.update(0, vec![add("a")]);
    // Compare persisted timestamp data, never elapsed time or freshness.
    let expected = i64::try_from(
        applied
            .event
            .unwrap()
            .event
            .meta
            .wall_clock
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    assert_eq!(summary(&f).updated_at_unix_ms, Some(expected));
    let ExecutionReply::ConversationPlanHistory(page) = f
        .query(ExecutionQuery::ReadConversationPlanHistory(
            PlanHistoryQuery {
                thread: target().thread,
                after_revision: None,
                limit: Some(1),
            },
        ))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].updated_at_unix_ms, Some(expected));
    assert_eq!(page.entries[0].revision, Revision(applied.revision));
}

#[test]
fn reads_page_at_one_revision_and_reject_stale_or_foreign_cursors() {
    let f = Fixture::new();
    assert_eq!(summary(&f).revision, Revision(0));
    assert_eq!(summary(&f).plan_id, None);
    let first = f.update(0, vec![add("a"), add("b")]);
    let ExecutionReply::ConversationPlanTree(page) = f.query(tree(None)).unwrap() else {
        panic!()
    };
    assert_eq!(page.revision, Revision(1));
    assert_eq!(page.nodes.len(), 1);
    let cursor = page.next_cursor.unwrap();
    let ExecutionReply::ConversationPlanTree(next) = f.query(tree(Some(cursor.clone()))).unwrap()
    else {
        panic!()
    };
    assert_eq!(next.revision, Revision(1));
    assert_ne!(page.nodes[0].task_id, next.nodes[0].task_id);
    assert!(next.next_cursor.is_none());
    let task = first.created[0].1.clone();
    let ExecutionReply::ConversationPlanTask(detail) = f
        .query(ExecutionQuery::GetConversationPlanTask(PlanTaskQuery {
            thread: target().thread,
            task_id: task.clone(),
        }))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(detail.node.description, "detail");
    assert_eq!(detail.revision, Revision(1));
    let foreign = ExecutionQuery::GetConversationPlanTask(PlanTaskQuery {
        thread: ThreadId::new("other").unwrap(),
        task_id: task.clone(),
    });
    assert_eq!(f.query(foreign).unwrap_err().code, ErrorCode::NotFound);
    f.update(
        1,
        vec![PlanOperation::Update {
            task: TaskRef::Id(task),
            title: Some("new".into()),
            description: None,
            result: Some("result".into()),
            blocker: None,
            weight: None,
            status: None,
        }],
    );
    assert_eq!(
        f.query(tree(Some(cursor))).unwrap_err().code,
        ErrorCode::Conflict
    );
    assert_eq!(
        f.query(tree(Some("bad".into()))).unwrap_err().code,
        ErrorCode::InvalidRequest
    );
    assert_eq!(summary(&f).revision, Revision(2));
    let mut bad = PlanTreeQuery {
        thread: target().thread,
        cursor: None,
        limit: Some(101),
    };
    assert_eq!(
        f.query(ExecutionQuery::ReadConversationPlanTree(bad.clone()))
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    bad.limit = Some(0);
    assert!(
        f.query(ExecutionQuery::ReadConversationPlanTree(bad))
            .is_err()
    );
}
#[test]
fn history_pages_and_re_reads_recover_from_missing_duplicate_reversed_hints() {
    let f = Fixture::new();
    let one = f.update(0, vec![add("a")]);
    let two = f.update(1, vec![add("b")]);
    let query = |after| {
        ExecutionQuery::ReadConversationPlanHistory(PlanHistoryQuery {
            thread: target().thread,
            after_revision: after,
            limit: Some(1),
        })
    };
    let ExecutionReply::ConversationPlanHistory(page) = f.query(query(None)).unwrap() else {
        panic!()
    };
    assert_eq!(page.entries[0].revision, Revision(1));
    assert_eq!(page.next_after_revision, Some(Revision(1)));
    let ExecutionReply::ConversationPlanHistory(last) =
        f.query(query(page.next_after_revision)).unwrap()
    else {
        panic!()
    };
    assert_eq!(last.entries[0].revision, Revision(2));
    assert!(last.next_after_revision.is_none());
    assert!(last.entries[0].change.is_some());
    assert!(last.entries[0].event_id > page.entries[0].event_id);
    // No hint was delivered for revision 2. A fresh query already sees it.
    assert_eq!(summary(&f).revision, Revision(2));
    let mut observed = summary(&f);
    for applied in [&two, &one, &one] {
        let EventKind::ConversationPlan(ConversationPlanEvent::Changed {
            thread_id,
            revision,
            ..
        }) = &applied.event.as_ref().unwrap().event.kind
        else {
            panic!()
        };
        let hint = ExecutionEvent::ConversationPlanChanged {
            thread: ThreadId::new(thread_id).unwrap(),
            revision: Revision(*revision),
        };
        hint.validate().unwrap();
        let encoded = serde_json::to_value(&hint).unwrap();
        assert!(encoded.to_string().len() < 256);
        assert!(encoded["payload"].get("nodes").is_none());
        observed = summary(&f);
        assert_eq!(observed.revision, Revision(2));
    }
    assert_eq!(observed.progress.node_count, 2);
    let restart = common::runtime().with_run_store(
        runtime::RunStore::open(
            &storage::StorageConfig {
                db_path: f._dir.path().join("plan.db"),
                ..Default::default()
            },
            f.db.handle(),
        )
        .unwrap(),
    );
    let area = ExecutionArea::with_runtime(restart);
    let q = ExecutionQuery::GetConversationPlan(target());
    assert!(area.query(&Query::Execution(q.clone()), &q).is_ok());
}

// Plan reads with the links of a plan's leaves.

use storage::conversation_plan::{
    PlanLinkBind, PlanLinkKind, PlanLinkProjection, PlanLinkSource, PlanLinkTarget, ProjectionGuard,
};

const LEAD: &str = "thread";

impl Fixture {
    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self._dir.path().join("plan.db")).unwrap()
    }
    fn lead(&self) {
        self.db
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: LEAD.into(),
                root_run_id: Some("thread-root".into()),
                chat_role: Some("Orchestrator".into()),
                ..Default::default()
            }])
            .unwrap();
    }
    /// Adds top-level leaves to the plan of `thread`, completed when named in `done`, and
    /// returns their task IDs in order.
    fn leaves(&self, thread: &str, titles: &[String], done: usize) -> Vec<String> {
        let handle = self.db.handle();
        let mut created = Vec::new();
        for (n, chunk) in titles.chunks(20).enumerate() {
            let revision = handle.conversation_plan_summary(thread).unwrap().revision;
            let applied = handle
                .update_conversation_plan(PlanUpdate {
                    thread_id: thread.into(),
                    expected_revision: revision,
                    source_run_id: None,
                    operations: chunk
                        .iter()
                        .enumerate()
                        .map(|(i, title)| PlanOperation::Add {
                            client_ref: format!("c{n}-{i}"),
                            parent: None,
                            position: None,
                            title: title.clone(),
                            description: None,
                            weight: None,
                            status: None,
                        })
                        .collect(),
                })
                .unwrap();
            created.extend(applied.created.into_iter().map(|(_, id)| id));
        }
        if done > 0 {
            handle
                .update_conversation_plan(PlanUpdate {
                    thread_id: thread.into(),
                    expected_revision: handle.conversation_plan_summary(thread).unwrap().revision,
                    source_run_id: None,
                    operations: created[..done]
                        .iter()
                        .map(|task| PlanOperation::Update {
                            task: TaskRef::Id(task.clone()),
                            title: None,
                            description: None,
                            result: None,
                            blocker: None,
                            weight: None,
                            status: Some(PlanTaskStatus::Completed),
                        })
                        .collect(),
                })
                .unwrap();
        }
        created
    }
    fn follow(&self, thread: &str, task: &str, run: &str) {
        self.db
            .handle()
            .bind_conversation_plan_link(PlanLinkBind {
                thread_id: thread.into(),
                source: PlanLinkSource {
                    kind: PlanLinkKind::Delegate,
                    source_id: run.into(),
                    parent_run_id: None,
                    generation: 0,
                },
                target: PlanLinkTarget::Existing {
                    task_id: task.into(),
                },
                initial_status: PlanTaskStatus::Pending,
                stamp: 0,
            })
            .unwrap();
    }
    fn open_lane(&self, n: u32) {
        self.db
            .handle()
            .create_lane_with_plan_link(
                storage::lanes::NewLane {
                    lane_id: format!("lane-{n}"),
                    thread_id: format!("thread-{n}"),
                    origin_thread_id: LEAD.into(),
                    origin_run_id: "thread-root".into(),
                    creation_key: format!("open-{n}"),
                    brief: storage::lanes::LaneBrief {
                        verification_requirements: Default::default(),
                        objective: "implement".into(),
                        inputs: vec![],
                        deliverables: vec![],
                        acceptance_criteria: vec!["verified".into()],
                        constraints: vec![],
                        workspace: Default::default(),
                        report_policy: event_bus::lane::LanePolicy::Attached,
                    },
                    start_seed: "seed".into(),
                    project_id: None,
                    project_root: None,
                    title: None,
                    at_ns: 1,
                },
                storage::conversation_plan::LaneLinkRequest {
                    task_id: None,
                    title: format!("lane {n}"),
                    fallback_title: format!("lane {n}"),
                    parent_run_id: None,
                },
            )
            .unwrap();
    }
    fn summary_of(&self, thread: &str) -> Result<PlanSummary, workbench_protocol::WorkbenchError> {
        let q = ExecutionQuery::GetConversationPlan(ThreadTarget {
            thread: ThreadId::new(thread).unwrap(),
        });
        match self.query(q)? {
            ExecutionReply::ConversationPlan(summary) => Ok(*summary),
            _ => panic!("wrong reply"),
        }
    }
    /// Every page of the tree of `thread`, followed from the first, each validated by
    /// [`Fixture::query`], and the number of pages.
    fn all_nodes(&self, thread: &str, limit: u32) -> (Vec<PlanNodeView>, usize) {
        let (mut nodes, mut pages, mut cursor) = (Vec::new(), 0, None);
        loop {
            let q = ExecutionQuery::ReadConversationPlanTree(PlanTreeQuery {
                thread: ThreadId::new(thread).unwrap(),
                cursor: cursor.take(),
                limit: Some(limit),
            });
            let ExecutionReply::ConversationPlanTree(page) = self.query(q).unwrap() else {
                panic!("wrong reply");
            };
            pages += 1;
            nodes.extend(page.nodes);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return (nodes, pages),
            }
        }
    }
}

fn titles(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}{i}")).collect()
}

fn lane_of(node: &PlanNodeView) -> Option<String> {
    match &node.link {
        Some(PlanNodeLink::Lane { lane }) => Some(lane.as_str().to_owned()),
        _ => None,
    }
}

fn run_of(node: &PlanNodeView) -> Option<String> {
    match &node.link {
        Some(PlanNodeLink::Run { run }) => Some(run.as_str().to_owned()),
        _ => None,
    }
}

#[test]
fn each_plan_reports_its_own_counts_and_links() {
    let f = Fixture::new();
    f.lead();
    f.leaves(LEAD, &titles("done", 2), 2);
    for n in 1..=4 {
        f.open_lane(n);
    }
    let x = f.leaves("plan-x", &titles("x", 3), 1);
    f.follow("plan-x", &x[2], "run-of-x");
    f.leaves("plan-y", &titles("y", 5), 4);

    let lead = f.summary_of(LEAD).unwrap();
    assert_eq!(
        (
            lead.progress.leaf_count,
            lead.progress.leaf_counts.completed,
            lead.lane_leaves
        ),
        (6, 2, 4)
    );
    let (nodes, _) = f.all_nodes(LEAD, 100);
    let mut lanes: Vec<_> = nodes.iter().filter_map(lane_of).collect();
    lanes.sort();
    assert_eq!(lanes, ["lane-1", "lane-2", "lane-3", "lane-4"]);
    assert!(nodes.iter().all(|node| run_of(node).is_none()));

    let x_summary = f.summary_of("plan-x").unwrap();
    assert_eq!(
        (
            x_summary.progress.leaf_counts.completed,
            x_summary.progress.leaf_count,
            x_summary.lane_leaves
        ),
        (1, 3, 0)
    );
    let (x_nodes, _) = f.all_nodes("plan-x", 100);
    assert_eq!(
        x_nodes.iter().filter_map(run_of).collect::<Vec<_>>(),
        ["run-of-x"]
    );
    assert_eq!(run_of(&x_nodes[2]).as_deref(), Some("run-of-x"));

    // What a thread listing shows of a plan comes from the same plan rows.
    let counts = storage::Database::open(&storage::StorageConfig {
        db_path: f._dir.path().join("plan.db"),
        ..Default::default()
    })
    .unwrap()
    .conversation_plan_leaf_counts(&["plan-x".into(), "plan-y".into()])
    .unwrap();
    assert_eq!((counts["plan-x"].completed, counts["plan-x"].total), (1, 3));
    assert_eq!((counts["plan-y"].completed, counts["plan-y"].total), (4, 5));
    assert_eq!(f.summary_of("plan-y").unwrap().lane_leaves, 0);
}

#[test]
fn a_leaf_keeps_its_run_after_it_completes_and_loses_it_when_the_tracking_ends() {
    let f = Fixture::new();
    let tasks = f.leaves("plan-x", &titles("l", 4), 0);
    // A parent with three children: the first and the third follow a run, the second did and
    // its tracking ended, the fourth never did.
    let parent =
        f.db.handle()
            .update_conversation_plan(PlanUpdate {
                thread_id: "plan-x".into(),
                expected_revision: f
                    .db
                    .handle()
                    .conversation_plan_summary("plan-x")
                    .unwrap()
                    .revision,
                source_run_id: None,
                operations: vec![
                    PlanOperation::Add {
                        client_ref: "p".into(),
                        parent: None,
                        position: None,
                        title: "parent".into(),
                        description: None,
                        weight: None,
                        status: None,
                    },
                    PlanOperation::Move {
                        task: TaskRef::Id(tasks[0].clone()),
                        parent: Some(TaskRef::Ref("p".into())),
                        position: None,
                    },
                    PlanOperation::Move {
                        task: TaskRef::Id(tasks[1].clone()),
                        parent: Some(TaskRef::Ref("p".into())),
                        position: None,
                    },
                    PlanOperation::Move {
                        task: TaskRef::Id(tasks[2].clone()),
                        parent: Some(TaskRef::Ref("p".into())),
                        position: None,
                    },
                ],
            })
            .unwrap()
            .created[0]
            .1
            .clone();
    for (task, run) in [
        (&tasks[0], "run-1"),
        (&tasks[1], "run-2"),
        (&tasks[2], "run-3"),
    ] {
        f.follow("plan-x", task, run);
    }
    f.db.handle()
        .project_conversation_plan_link(PlanLinkProjection {
            kind: PlanLinkKind::Delegate,
            source_id: "run-2".into(),
            generation: None,
            stamp: 1,
            status: PlanTaskStatus::Completed,
            guard: ProjectionGuard::End,
            source_run_id: None,
        })
        .unwrap();
    // A leaf that completed under a link that stays keeps showing it.
    f.db.handle()
        .project_conversation_plan_link(PlanLinkProjection {
            kind: PlanLinkKind::Delegate,
            source_id: "run-3".into(),
            generation: None,
            stamp: 1,
            status: PlanTaskStatus::Completed,
            guard: ProjectionGuard::Any,
            source_run_id: None,
        })
        .unwrap();
    let (nodes, _) = f.all_nodes("plan-x", 100);
    let linked: Vec<_> = nodes
        .iter()
        .filter(|node| node.parent_id.as_deref() == Some(parent.as_str()))
        .map(|node| (node.task_id.clone(), run_of(node)))
        .collect();
    let by = |task: &String| linked.iter().find(|(id, _)| id == task).unwrap().1.clone();
    assert_eq!(by(&tasks[0]).as_deref(), Some("run-1"));
    assert_eq!(by(&tasks[1]), None, "an ended link is left out");
    assert_eq!(by(&tasks[2]).as_deref(), Some("run-3"));
    assert_eq!(
        linked.iter().filter(|(_, run)| run.is_some()).count(),
        2,
        "the run count under the parent"
    );
    let free = nodes.iter().find(|node| node.task_id == tasks[3]).unwrap();
    assert!(free.link.is_none());
}

fn run_id(n: usize) -> String {
    (0..128)
        .map(|j| if (n >> (j % 7)) & 1 == 1 { '"' } else { '\\' })
        .collect()
}

#[test]
fn a_full_page_of_worst_case_links_is_read_across_pages_and_validates() {
    let f = Fixture::new();
    let tasks = f.leaves("plan-x", &titles("leaf-", 100), 0);
    for (n, task) in tasks.iter().enumerate() {
        f.follow("plan-x", task, &run_id(n));
    }
    let (nodes, pages) = f.all_nodes("plan-x", 100);
    assert!(pages > 1, "the 12 KiB cut ends the first page");
    let mut runs: Vec<_> = nodes.iter().filter_map(run_of).collect();
    runs.sort();
    runs.dedup();
    assert_eq!(runs.len(), 100);
    assert_eq!(nodes.len(), 100);
}

#[test]
fn a_detach_hides_the_link_before_any_sync_and_a_moved_plan_keeps_none() {
    let f = Fixture::new();
    f.lead();
    f.open_lane(1);
    f.open_lane(2);
    assert_eq!(f.summary_of(LEAD).unwrap().lane_leaves, 2);
    f.db.handle()
        .apply_lane_management_transition(
            storage::lane_management::LaneManagementRequest {
                operation_id: "detach".into(),
                lane_id: "lane-1".into(),
                expected_management_revision: 1,
                action: storage::lane_management::LaneManagementAction::Detach,
            },
            storage::lane_management::LaneManagementActor::User,
            Some(storage::lane_management::LaneAttachGuard {
                pinned: false,
                archived: false,
            }),
            40,
        )
        .unwrap();
    assert_eq!(f.summary_of(LEAD).unwrap().lane_leaves, 1);
    let (nodes, _) = f.all_nodes(LEAD, 100);
    assert_eq!(
        nodes.iter().filter_map(lane_of).collect::<Vec<_>>(),
        ["lane-2"]
    );

    // The plan moves to another thread: the old owner reports none, and the plan that moved
    // follows nothing there.
    let plan = f.summary_of(LEAD).unwrap().plan_id.unwrap();
    assert!(
        f.db.handle()
            .rebind_conversation_plan(LEAD, "thread-2")
            .unwrap()
    );
    assert_eq!(f.summary_of(LEAD).unwrap().plan_id, None);
    assert!(f.all_nodes(LEAD, 100).0.is_empty());
    let moved = f.summary_of("thread-2").unwrap();
    assert_eq!(
        (moved.plan_id.as_deref(), moved.lane_leaves),
        (Some(plan.as_str()), 0)
    );
    let (moved_nodes, _) = f.all_nodes("thread-2", 100);
    assert!(!moved_nodes.is_empty() && moved_nodes.iter().all(|node| node.link.is_none()));
}

/// The row-skipped diagnostics the bus carries up to a marker that is emitted after them.
async fn skips(
    f: &Fixture,
    events: &mut event_bus::EventReceiver,
) -> Vec<(String, Option<String>)> {
    f.bus
        .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "test".into(),
            severity: event_bus::DiagnosticSeverity::Info,
            code: "test.marker".into(),
            detail: String::new(),
            run_id: None,
            thread_id: None,
            call_id: None,
        }));
    let mut seen = Vec::new();
    loop {
        let EventKind::Diagnostic(diagnostic) = events.recv().await.unwrap().kind else {
            continue;
        };
        if diagnostic.code == "test.marker" {
            return seen;
        }
        if diagnostic.code == event_bus::event::diagnostic_codes::WORKBENCH_MODEL_ROW_SKIPPED {
            seen.push((diagnostic.detail, diagnostic.thread_id));
        }
    }
}

#[tokio::test]
async fn an_unreadable_link_hides_only_itself_and_is_told_once_per_growth() {
    let f = Fixture::new();
    let mut events = f.bus.subscribe();
    f.lead();
    let tasks = f.leaves(LEAD, &titles("n", 4), 0);
    f.follow(LEAD, &tasks[0], "run-n1");
    f.follow(LEAD, &tasks[1], "run-n2");
    f.follow(LEAD, &tasks[2], "run-with-\u{1}-control");
    f.sql()
        .execute(
            "UPDATE conversation_plan_links SET generation = 'bad' WHERE source_id = 'run-n2'",
            [],
        )
        .unwrap();

    let read_all = |f: &Fixture| {
        let (nodes, pages) = f.all_nodes(LEAD, 1);
        assert_eq!(pages, 4);
        assert_eq!(run_of(&nodes[0]).as_deref(), Some("run-n1"));
        assert!(nodes[1..].iter().all(|node| node.link.is_none()));
        assert!(f.summary_of(LEAD).is_ok());
    };
    read_all(&f);
    // n2 does not decode and n3's identifier does not fit the wire.
    assert_eq!(
        skips(&f, &mut events).await,
        [("kind=plan_link count=2".to_owned(), Some(LEAD.to_owned()))]
    );
    read_all(&f);
    assert!(skips(&f, &mut events).await.is_empty(), "told once");

    f.follow(LEAD, &tasks[3], "run-n4");
    f.sql()
        .execute(
            "UPDATE conversation_plan_links SET generation = 'bad' WHERE source_id = 'run-n4'",
            [],
        )
        .unwrap();
    assert!(f.summary_of(LEAD).is_ok());
    assert_eq!(
        skips(&f, &mut events).await,
        [("kind=plan_link count=3".to_owned(), Some(LEAD.to_owned()))]
    );

    // A database error is an error of the read, never an empty list and never a skip.
    f.open_lane(1);
    f.sql()
        .execute_batch("ALTER TABLE lane_management_receipts RENAME TO receipts_away;")
        .unwrap();
    assert!(f.summary_of(LEAD).is_err());
    f.sql()
        .execute_batch("ALTER TABLE receipts_away RENAME TO lane_management_receipts;")
        .unwrap();
    assert!(skips(&f, &mut events).await.is_empty());
}
