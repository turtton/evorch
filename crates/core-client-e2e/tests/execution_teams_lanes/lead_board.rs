//! The lead's board read model over the real core: the lanes, plans, delegated run and
//! attention are made by the real tools and lane operations, and the desktop and a Web client
//! read the same board from them.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gui::core_client::features::lanes::{
    BoardView, HeaderView, LaneAttention, TreeView, link_phase, subtree_runs,
};
use gui::core_client::features::{Feature, FeatureId, FeatureReply, Features};
use serde_json::json;
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::lane_management::{
    LaneManagementAction, LaneManagementOperationId, LaneManagementRequest, ManageLane,
};
use workbench_protocol::namespaces::LanesCommand;
use workbench_protocol::namespaces::execution::plan::{PlanNodeLink, PlanNodeView};
use workbench_protocol::views::RunPhase;
use workbench_protocol::wire::Revision;

const X: &str = "board lane x";
const Y: &str = "board lane y";
const CHILD: &str = "board-child-task";
const OTHER_LEAD: &str = "lead-b";

/// The tool calls that set the board up, chosen by what a run was told: the lead plans and
/// opens two lanes, each lane root plans, and X's delegates one task. The delegated child is
/// left to the held model. Every other turn of the lead and the lane roots only answers.
pub(super) struct BoardScript {
    lead: String,
    answered: AtomicUsize,
}

impl BoardScript {
    fn new(lead: runtime::RunId) -> Self {
        Self {
            lead: lead.to_string(),
            answered: AtomicUsize::new(0),
        }
    }

    pub(super) fn respond(
        &self,
        run: &str,
        messages: &[providers::Message],
    ) -> Option<providers::ChatResponse> {
        let told = |marker: &str| {
            messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| {
                    matches!(block, providers::ContentBlock::Text { text } if text.contains(marker))
                })
        };
        let response = if run == self.lead {
            lead_turn(messages)
        } else if told(CHILD) {
            return None;
        } else if told(X) {
            x_turn(messages)
        } else if told(Y) {
            y_turn(messages)
        } else {
            return None;
        };
        self.answered.fetch_add(1, Ordering::SeqCst);
        Some(response.unwrap_or_else(|| {
            LearningScript::reply(
                providers::ContentBlock::Text {
                    text: "done".into(),
                },
                providers::FinishReason::Stop,
            )
        }))
    }
}

fn plan(id: &str, leaves: usize, completed: usize) -> providers::ChatResponse {
    let operations: Vec<_> = (0..leaves)
        .map(|n| {
            json!({"op": "add", "client_ref": format!("t{n}"), "title": format!("t{n}"),
                "status": if n < completed { "completed" } else { "pending" }})
        })
        .collect();
    LearningScript::call(
        id,
        "plan_update",
        json!({"expected_revision": 0, "operations": operations}),
    )
}

fn open_lane(id: &str, objective: &str) -> providers::ChatResponse {
    LearningScript::call(
        id,
        "lane_open",
        json!({"brief": {"objective": objective, "inputs": [], "deliverables": ["patch"],
            "acceptance_criteria": ["review"], "constraints": [], "workspace": {},
            "report_policy": "attached"}}),
    )
}

fn lead_turn(messages: &[providers::Message]) -> Option<providers::ChatResponse> {
    let done = |id| QuestionScript::has_result(messages, id);
    if !done("lead_plan") {
        Some(plan("lead_plan", 3, 1))
    } else if !done("open_x") {
        Some(open_lane("open_x", X))
    } else if !done("open_y") {
        Some(open_lane("open_y", Y))
    } else {
        None
    }
}

fn x_turn(messages: &[providers::Message]) -> Option<providers::ChatResponse> {
    if !QuestionScript::has_result(messages, "x_plan") {
        return Some(plan("x_plan", 3, 2));
    }
    if QuestionScript::has_result(messages, "x_delegate") {
        return None;
    }
    let planned = LearningScript::result(messages, "x_plan").expect("the plan was accepted");
    let pending = planned["created"]
        .as_array()
        .and_then(|created| created.iter().find(|pair| pair[0] == "t2"))
        .expect("the pending task was created");
    Some(LearningScript::call(
        "x_delegate",
        "delegate",
        json!({"target": {"role": "worker"}, "prompt": CHILD, "plan_task_id": pending[1]}),
    ))
}

fn y_turn(messages: &[providers::Message]) -> Option<providers::ChatResponse> {
    (!QuestionScript::has_result(messages, "y_plan")).then(|| plan("y_plan", 4, 3))
}

type Probe = Box<dyn Fn(&BoardView<'_>) -> bool + Send>;

/// Whether the desktop's screens declare the board shown, and a check of every drawn frame.
#[derive(Default)]
pub(super) struct BoardWatch {
    shown: AtomicBool,
    probe: Mutex<Option<Probe>>,
    violated: AtomicBool,
}

impl BoardWatch {
    pub(super) fn before_frame(&self, features: &mut Features, egui: &egui::Context) {
        if self.shown.load(Ordering::SeqCst)
            && let Some(lanes) = features.lanes_mut()
        {
            lanes.show_board(egui);
        }
    }

    pub(super) fn after_frame(&self, features: &Features, cache: &gui::core_client::cache::Cache) {
        if let Some(probe) = self.probe.lock().unwrap().as_ref()
            && let Some(view) = features.lanes().and_then(|lanes| lanes.board(cache))
            && probe(&view)
        {
            self.violated.store(true, Ordering::SeqCst);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    lane: LaneId,
    thread: ThreadId,
    root: Option<RunId>,
    objective: String,
    revision: Revision,
    progress: Option<(u32, u32)>,
    strip: Vec<(String, RunPhase)>,
    attention_known: bool,
    group_revision: Option<Revision>,
}

#[derive(Debug, Default)]
struct Seen {
    /// Completed leaves, leaves, and the leaves that follow a lane.
    header: Option<(u32, u32, u32)>,
    rows: Vec<Row>,
    fetched: usize,
    more_lanes: bool,
    unreadable: bool,
    settled: bool,
}

impl Seen {
    fn row(&self, objective: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.objective == objective)
    }
}

fn header_of(view: &BoardView<'_>) -> Option<(u32, u32, u32)> {
    match view.header {
        HeaderView::Plan {
            summary,
            stale: false,
        } => Some((
            summary.progress.leaf_counts.completed,
            summary.progress.leaf_count,
            summary.lane_leaves,
        )),
        _ => None,
    }
}

fn seen(shared: &Arc<Mutex<Shared>>) -> Seen {
    let state = shared.lock().unwrap();
    let Some(view) = state
        .features
        .lanes()
        .and_then(|lanes| lanes.board(&state.cache))
    else {
        return Seen::default();
    };
    Seen {
        header: header_of(&view),
        rows: view
            .rows
            .iter()
            .map(|row| Row {
                lane: row.lane.lane_id.clone(),
                thread: row.lane.thread_id.clone(),
                root: row.lane.root_run.clone(),
                objective: row.lane.objective_preview.clone(),
                revision: row.lane.management_revision,
                progress: row.progress.map(|p| (p.completed, p.total)),
                strip: row
                    .runs
                    .iter()
                    .map(|run| (run.id.as_str().to_owned(), run.phase))
                    .collect(),
                attention_known: !matches!(row.attention, LaneAttention::Unknown),
                group_revision: view
                    .attention
                    .groups()
                    .find(|group| group.group.lane == row.lane.lane_id)
                    .and_then(|group| group.group.management_revision),
            })
            .collect(),
        fetched: view.attention.fetched,
        more_lanes: view.more_lanes,
        unreadable: view.unreadable_lanes.is_some(),
        settled: view.settled,
    }
}

/// The loaded tree of `lane`.
fn tree(shared: &Arc<Mutex<Shared>>, lane: &LaneId) -> Option<Vec<PlanNodeView>> {
    let state = shared.lock().unwrap();
    let view = state.features.lanes()?.board(&state.cache)?;
    match view.rows.iter().find(|row| row.lane.lane_id == *lane)?.tree {
        Some(TreeView::Loaded {
            nodes,
            stale: false,
            ..
        }) => Some(nodes.to_vec()),
        _ => None,
    }
}

/// The pending task of X follows the delegated child, and its phase is the cached one.
fn assert_child_link(
    shared: &Arc<Mutex<Shared>>,
    lane: &Row,
    child: &RunId,
    nodes: &[PlanNodeView],
) {
    let task = nodes
        .iter()
        .find(|node| node.title == "t2")
        .expect("the delegated task");
    assert_eq!(task.link, Some(PlanNodeLink::Run { run: child.clone() }));
    assert_eq!(subtree_runs(nodes, &task.task_id), 1);
    let state = shared.lock().unwrap();
    let cached = state.cache.runs[child.as_str()].phase;
    assert_eq!(link_phase(&state.cache, &lane.thread, child), Some(cached));
}

/// The runs of `thread` as the Web client lists them, by id.
async fn web_runs(world: &World, id: &str, thread: &ThreadId) -> Vec<RunSummary> {
    let QueryReply::Execution(ExecutionReply::Runs(page)) = world
        .web(
            id,
            Query::Execution(ExecutionQuery::ListRuns(ThreadQuery {
                thread: thread.clone(),
                page: Default::default(),
            })),
        )
        .await
    else {
        panic!("runs expected");
    };
    assert!(page.next_cursor.is_none());
    let mut runs = page.items;
    runs.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    runs
}

fn strip(runs: &[RunSummary]) -> Vec<(String, RunPhase)> {
    runs.iter()
        .map(|run| (run.id.as_str().to_owned(), run.phase))
        .collect()
}

/// A Web client's board: the same read model, its reads sent over HTTP and its cache filled
/// from the Web client's own listings.
struct WebBoard {
    shared: Arc<Mutex<Shared>>,
    harness: Harness<'static>,
    asked: Arc<Mutex<Vec<FeatureAction>>>,
    sent: usize,
}

impl WebBoard {
    async fn new(world: &World, threads: &[&ThreadId]) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let QueryReply::Workspace(WorkspaceReply::Threads(listed)) = world
            .web(
                "board-web-threads",
                Query::Workspace(WorkspaceQuery::ListThreads(ListThreads {
                    project: world.project.clone(),
                    page: Default::default(),
                })),
            )
            .await
        else {
            panic!("threads expected");
        };
        let mut runs = Vec::new();
        for (n, thread) in threads.iter().enumerate() {
            runs.extend(web_runs(world, &format!("board-web-runs-{n}"), thread).await);
        }
        {
            let mut state = shared.lock().unwrap();
            state.connected = true;
            state.capabilities = vec![
                workbench_protocol::handshake::Capability::Queries,
                workbench_protocol::handshake::Capability::Commands,
            ];
            for thread in listed.items {
                state
                    .cache
                    .threads
                    .insert(thread.id.as_str().to_owned(), thread);
            }
            for run in runs {
                state.cache.runs.insert(run.id.as_str().to_owned(), run);
            }
        }
        let asked = Arc::new(Mutex::new(Vec::new()));
        let harness = {
            let (shared, asked) = (shared.clone(), asked.clone());
            Harness::builder()
                .with_accessibility_check(false)
                .allow_missing_glyphs()
                .with_step_dt(FRAME)
                .build_ui(move |ui| {
                    let selection = Selection {
                        project: None,
                        thread: Some(ThreadId::new(LEAD).unwrap()),
                    };
                    let mut state = shared.lock().unwrap();
                    let state = &mut *state;
                    if let Some(lanes) = state.features.lanes_mut() {
                        lanes.show_board(ui.ctx());
                    }
                    let view = FeatureView {
                        reads_held: false,
                        connected: state.connected,
                        capabilities: &state.capabilities,
                        cache: &state.cache,
                        selection: &selection,
                    };
                    let frame = state.features.render(ui, view);
                    // Tags are per feature: another feature's request is never answered here.
                    asked.lock().unwrap().extend(
                        frame
                            .actions
                            .into_iter()
                            .filter(|action| action.feature == FeatureId::Lanes),
                    );
                })
        };
        Self {
            shared,
            harness,
            asked,
            sent: 0,
        }
    }

    /// Draws and answers until the board has nothing left to read.
    async fn settle(&mut self, world: &World) {
        loop {
            self.harness.run_steps(FRAMES_PER_FLUSH);
            let asked = std::mem::take(&mut *self.asked.lock().unwrap());
            if asked.is_empty() && seen(&self.shared).settled {
                return;
            }
            for action in asked {
                let FeatureRequest::Query(query) = action.request else {
                    panic!("the board only reads");
                };
                self.sent += 1;
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .lanes_mut()
                    .expect("the lanes feature")
                    .query_sending(action.tag);
                let reply = world.web(&format!("board-web-{}", self.sent), query).await;
                self.shared.lock().unwrap().features.reply(
                    FeatureId::Lanes,
                    action.tag,
                    FeatureReply::Query(Ok(reply)),
                );
            }
        }
    }
}

async fn web_plan(world: &World, id: &str) -> u32 {
    let QueryReply::Execution(ExecutionReply::ConversationPlan(summary)) = world
        .web(
            id,
            Query::Execution(ExecutionQuery::GetConversationPlan(ThreadTarget {
                thread: ThreadId::new(LEAD).unwrap(),
            })),
        )
        .await
    else {
        panic!("a plan expected");
    };
    summary.lane_leaves
}

/// A management operation on `lane`, sent as a person at the Web client does.
async fn manage(
    world: &World,
    operation: &str,
    lane: &LaneId,
    revision: Revision,
    action: LaneManagementAction,
    family: Option<workbench_protocol::lane_management::LaneFamilyRevision>,
) {
    let reply = world
        .web_command(
            operation,
            Command::Lanes(LanesCommand::ManageLane(ManageLane {
                request: LaneManagementRequest {
                    operation_id: LaneManagementOperationId::new(operation).unwrap(),
                    lane_id: lane.clone(),
                    expected_management_revision: revision,
                    action,
                },
                expected_family_revision: family,
            })),
        )
        .await;
    assert!(matches!(reply, ReplyPayload::Command(_)), "{reply:?}");
}

// Given: a lead whose model plans three tasks (one done) and opens two lanes; lane X plans
//   three tasks (two done) and delegates the open one to a child that stays running; lane Y
//   plans four (three done)
// When: the desktop and a Web client show the lead's board and expand X, the desktop selects
//   another lead and comes back, and X is detached and attached again
// Then: both read the header from the lead's plan, each row from its lane, the runs before
//   any expansion and the link of the delegated task; no frame of the other lead shows what
//   was the first one's; the lane that was detached and attached counts once; and no read
//   calls a model
#[tokio::test(flavor = "multi_thread")]
async fn the_lead_board_reads_the_same_plans_lanes_runs_and_attention_on_desktop_and_web() {
    let world = start().await;
    let side = world.boot.storage_writer().clone();
    let project_root = world._dir.path().canonicalize().unwrap();
    let upsert = |thread: &str| storage::threads::ThreadUpsert {
        thread_id: thread.to_owned(),
        project_id: Some(world.project.as_str().to_owned()),
        project_root: Some(project_root.to_string_lossy().into_owned()),
        ..Default::default()
    };
    side.upsert_threads_host(&[upsert(LEAD)]).unwrap();
    let script = Arc::new(BoardScript::new(world.lead));
    *world.model.5.lock().unwrap() = Some(script.clone());
    world.model.1.send_replace(false);
    let held = world.model.2.load(Ordering::SeqCst);
    world
        .boot
        .runtime
        .send_message(world.lead, "board setup".into())
        .unwrap();

    let mut desktop = world.desktop();
    desktop.board.shown.store(true, Ordering::SeqCst);
    desktop.select(LEAD);
    desktop
        .until(|d| {
            let seen = seen(&d.shared);
            [X, Y]
                .iter()
                .all(|objective| seen.row(objective).is_some_and(|row| row.root.is_some()))
        })
        .await;
    let first = seen(&world.shared);
    let (x, y) = (first.row(X).unwrap().clone(), first.row(Y).unwrap().clone());
    let changed = world.shared.lock().unwrap().changed.clone();
    let child = loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        let child = world
            .shared
            .lock()
            .unwrap()
            .cache
            .runs
            .values()
            .find(|run| run.thread == x.thread && run.parent_run == x.root)
            .map(|run| run.id.clone());
        if let Some(child) = child {
            break child;
        }
        notification.await;
    };
    let child_run: runtime::RunId = child.as_str().parse().unwrap();
    turns_reached(&world.model, held + 1).await;
    reached(&world.boot.runtime, child_run, AgentRunPhase::Running).await;
    assert_eq!(world.model.2.load(Ordering::SeqCst), held + 1);
    // X's root waits inside `delegate`; the lead's and Y's roots finished their turns.
    let y_root: runtime::RunId = y.root.as_ref().unwrap().as_str().parse().unwrap();
    waiting(&world.boot.runtime, world.lead).await;
    waiting(&world.boot.runtime, y_root).await;
    let calls = || world.model.2.load(Ordering::SeqCst) + script.answered.load(Ordering::SeqCst);
    let calls_before = calls();

    // Desktop.
    let x_runs = strip(&web_runs(&world, "board-x-runs", &x.thread).await);
    let y_runs = strip(&web_runs(&world, "board-y-runs", &y.thread).await);
    assert_eq!(x_runs.len(), 2, "X's root and its child: {x_runs:?}");
    desktop
        .until(|d| {
            let seen = seen(&d.shared);
            let lead_progress = d.shared.lock().unwrap().cache.threads[LEAD]
                .plan_progress
                .map(|p| (p.completed, p.total));
            seen.settled
                && lead_progress == Some((1, 5))
                && seen
                    .row(X)
                    .is_some_and(|row| row.progress == Some((2, 3)) && row.strip == x_runs)
                && seen
                    .row(Y)
                    .is_some_and(|row| row.progress == Some((3, 4)) && row.strip == y_runs)
        })
        .await;
    let shown = seen(&world.shared);
    assert_eq!(shown.header, Some((1, 5, 2)));
    assert_eq!(shown.rows.len(), 2);
    for row in &shown.rows {
        assert!(row.attention_known, "{row:?}");
        assert_eq!(row.group_revision, Some(row.revision));
    }
    let native = workbench_client::WorkbenchClient::connect(
        workbench_client::UnixTransport::connect(&world.socket)
            .await
            .unwrap(),
        workbench_client::ClientConfig::new(
            ClientId::new("native-board").unwrap(),
            workbench_protocol::handshake::BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        ),
    )
    .await
    .unwrap();
    let attention = lead_attention_now(&world, &native, "board").await;
    let items: usize = attention.groups.iter().map(|group| group.items.len()).sum();
    assert_eq!(shown.fetched, items);
    assert!(!shown.more_lanes && !shown.unreadable);
    let x = shown.row(X).unwrap().clone();
    world
        .shared
        .lock()
        .unwrap()
        .features
        .lanes_mut()
        .unwrap()
        .expand_lane(&x.lane);
    desktop
        .until(|d| seen(&d.shared).settled && tree(&d.shared, &x.lane).is_some())
        .await;
    let nodes = tree(&world.shared, &x.lane).unwrap();
    assert_child_link(&world.shared, &x, &child, &nodes);

    // Web.
    let lead_thread = ThreadId::new(LEAD).unwrap();
    let mut web = WebBoard::new(&world, &[&lead_thread, &x.thread, &y.thread]).await;
    web.settle(&world).await;
    let read = seen(&web.shared);
    assert_eq!(read.header, shown.header);
    // The list is ordered by latest activity when it is read, so rows are compared by lane.
    let facts = |seen: &Seen| {
        let mut facts: Vec<_> = seen
            .rows
            .iter()
            .map(|row| {
                (
                    row.lane.clone(),
                    row.thread.clone(),
                    row.revision,
                    row.progress,
                    row.attention_known,
                )
            })
            .collect();
        facts.sort_by(|a, b| a.0.cmp(&b.0));
        facts
    };
    assert_eq!(facts(&read), facts(&shown));
    for (objective, thread) in [(X, &x.thread), (Y, &y.thread)] {
        let listed = strip(&web_runs(&world, "board-web-again", thread).await);
        assert_eq!(read.row(objective).unwrap().strip, listed);
    }
    assert_eq!(read.fetched, shown.fetched);
    web.shared
        .lock()
        .unwrap()
        .features
        .lanes_mut()
        .unwrap()
        .expand_lane(&x.lane);
    web.settle(&world).await;
    let nodes = tree(&web.shared, &x.lane).expect("the Web client's tree");
    assert_child_link(&web.shared, read.row(X).unwrap(), &child, &nodes);

    // Another lead: no frame shows it with anything of the first.
    side.upsert_threads_host(&[upsert(OTHER_LEAD)]).unwrap();
    side.update_conversation_plan(storage::conversation_plan::PlanUpdate {
        thread_id: OTHER_LEAD.into(),
        expected_revision: 0,
        source_run_id: None,
        operations: serde_json::from_value(json!([
            {"op": "add", "client_ref": "a", "title": "a"},
            {"op": "add", "client_ref": "b", "title": "b"}
        ]))
        .unwrap(),
    })
    .unwrap();
    let firsts = [x.lane.clone(), y.lane.clone()];
    *desktop.board.probe.lock().unwrap() = Some(Box::new(move |view| {
        // A stale summary of the first lead counts as well.
        let first_header = matches!(view.header, HeaderView::Plan { summary, .. }
            if summary.progress.leaf_count == 5);
        view.lead.as_str() == OTHER_LEAD
            && (first_header
                || view
                    .rows
                    .iter()
                    .any(|row| firsts.contains(&row.lane.lane_id)))
    }));
    desktop.select(OTHER_LEAD);
    desktop
        .until(|d| {
            let seen = seen(&d.shared);
            seen.header == Some((0, 2, 0)) && seen.rows.is_empty()
        })
        .await;
    assert!(!desktop.board.violated.load(Ordering::SeqCst));
    *desktop.board.probe.lock().unwrap() = None;
    desktop.select(LEAD);
    desktop
        .until(|d| seen(&d.shared).header == Some((1, 5, 2)))
        .await;
    assert_eq!(calls(), calls_before, "a read of the board called a model");

    // Detached and attached again, X counts once.
    desktop
        .until(|d| seen(&d.shared).row(X).is_some() && seen(&d.shared).settled)
        .await;
    let before = seen(&world.shared).row(X).unwrap().revision;
    manage(
        &world,
        "board-detach",
        &x.lane,
        before,
        LaneManagementAction::Detach,
        None,
    )
    .await;
    desktop
        .until(|d| {
            let seen = seen(&d.shared);
            seen.row(X).is_none() && seen.header.is_some_and(|(_, _, lanes)| lanes == 1)
        })
        .await;
    let ReplyPayload::Query(QueryReply::Lanes(LanesReply::LaneManagement(state))) = request(
        &world.backend,
        "board-detached-state",
        RequestBody::Query(Query::Lanes(LanesQuery::GetLaneManagement {
            lane_id: x.lane.clone(),
        })),
    ) else {
        panic!("the management state expected");
    };
    manage(
        &world,
        "board-reattach",
        &x.lane,
        state.management_revision,
        LaneManagementAction::Reattach {
            lead_thread_id: lead_thread.clone(),
            expected_lead_root_run_id: RunId::new(world.lead.to_string()).unwrap(),
        },
        state.family_revision,
    )
    .await;
    desktop
        .until(|d| {
            let seen = seen(&d.shared);
            seen.settled && seen.row(X).is_some_and(|row| row.revision.0 > before.0)
        })
        .await;
    let attached = seen(&world.shared);
    assert_eq!(attached.header.map(|(_, _, lanes)| lanes), Some(1));
    assert_eq!(web_plan(&world, "board-web-plan").await, 1);

    let x_root: runtime::RunId = x.root.as_ref().unwrap().as_str().parse().unwrap();
    for run in [child_run, x_root, y_root, world.lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}
