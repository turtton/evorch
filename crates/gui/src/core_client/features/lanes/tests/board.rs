//! The board and Decisions read model, driven without drawing: which reads are sent and when,
//! which answers are applied, and what is told as unknown. Time is moved by hand.
use super::*;
use crate::core_client::cache::Cache;
use crate::core_client::features::data::DataInbox;
use crate::core_client::features::{FeatureFrame, FeatureView, Features, Selection};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use web_time::Instant;
use workbench_protocol::namespaces::{
    ExecutionEvent, QuestionsEvent,
    pull_requests::{PullRequestChange, PullRequestRef, PullRequestsEvent},
};
use workbench_protocol::wire::Sequence;

/// A read the board asked for.
#[derive(Debug, Clone, PartialEq)]
enum Read {
    List(String, Option<String>),
    Header(String),
    Attention(String, Option<String>),
    Tree(String, Option<String>),
    Detail(String),
}

fn list(cursor: Option<&str>) -> Read {
    Read::List("lead".into(), cursor.map(str::to_owned))
}

fn header() -> Read {
    Read::Header("lead".into())
}

fn attention(after: Option<&str>) -> Read {
    Read::Attention("lead".into(), after.map(str::to_owned))
}

fn tree(thread: &str, cursor: Option<&str>) -> Read {
    Read::Tree(thread.into(), cursor.map(str::to_owned))
}

struct Sent(Vec<(u64, Read)>);

impl Sent {
    fn reads(&self) -> Vec<Read> {
        self.0.iter().map(|(_, read)| read.clone()).collect()
    }

    fn tag(&self, wanted: &Read) -> u64 {
        self.0
            .iter()
            .find(|(_, read)| read == wanted)
            .unwrap_or_else(|| panic!("{wanted:?} was not asked for: {:?}", self.0))
            .0
    }

    fn without_details(&self) -> Sent {
        Sent(
            self.0
                .iter()
                .filter(|(_, read)| !matches!(read, Read::Detail(_)))
                .cloned()
                .collect(),
        )
    }

    fn trees(&self) -> Vec<Read> {
        self.reads()
            .into_iter()
            .filter(|read| matches!(read, Read::Tree(..)))
            .collect()
    }
}

fn read_of(action: &FeatureAction) -> Read {
    let cursor = |page: &workbench_protocol::queries::PageRequest| {
        page.cursor.as_ref().map(|c| c.as_str().to_owned())
    };
    match query_of(action) {
        Query::Lanes(LanesQuery::ListLanes(q)) if !q.detached => {
            Read::List(q.lead_thread.as_str().into(), cursor(&q.page))
        }
        Query::Lanes(LanesQuery::GetLane { lane_id }) => Read::Detail(lane_id.as_str().into()),
        Query::Lanes(LanesQuery::ListLeadAttention(q)) => Read::Attention(
            q.lead_thread.as_str().into(),
            q.after.as_ref().map(|c| c.as_str().to_owned()),
        ),
        Query::Execution(ExecutionQuery::GetConversationPlan(q)) => {
            Read::Header(q.thread.as_str().into())
        }
        Query::Execution(ExecutionQuery::ReadConversationPlanTree(q)) => {
            assert_eq!(q.limit, Some(100));
            Read::Tree(q.thread.as_str().into(), q.cursor.clone())
        }
        other => panic!("the board does not ask for {other:?}"),
    }
}

struct Rig {
    feature: LanesFeature,
    cache: Cache,
    selection: Selection,
    frame: FeatureFrame,
    egui: egui::Context,
    now: Arc<Mutex<Instant>>,
    reads_held: bool,
    minimized: bool,
}

fn rig() -> Rig {
    let now = Arc::new(Mutex::new(Instant::now()));
    let clock = now.clone();
    Rig {
        feature: LanesFeature {
            clock: Clock::from_fn(move || *clock.lock().unwrap()),
            ..LanesFeature::default()
        },
        cache: Cache::default(),
        selection: Selection {
            project: None,
            thread: Some(thread_id("lead")),
        },
        frame: FeatureFrame::default(),
        egui: egui::Context::default(),
        now,
        reads_held: false,
        minimized: false,
    }
}

impl Rig {
    /// One composition pass with the Lanes tab closed; every read leaves at once, as the
    /// connection would send it.
    fn pass(&mut self, board: bool, decisions: bool) -> Sent {
        if board {
            self.feature.show_board(&self.egui);
        }
        if decisions {
            self.feature.show_decisions(&self.egui);
        }
        let capabilities = [Capability::Queries, Capability::Commands];
        let mut data = DataInbox::default();
        let mut ctx = FeatureContext {
            feature: FeatureId::Lanes,
            view: FeatureView {
                connected: true,
                reads_held: self.reads_held,
                capabilities: &capabilities,
                cache: &self.cache,
                selection: &self.selection,
            },
            frame: &mut self.frame,
            data: &mut data,
        };
        self.feature.maintain(
            &mut ctx,
            Visibility {
                available: true,
                expanded: false,
                minimized: self.minimized,
            },
        );
        let actions = std::mem::take(&mut self.frame.actions);
        Sent(
            actions
                .iter()
                .map(|action| {
                    self.feature.query_sending(action.tag);
                    (action.tag, read_of(action))
                })
                .collect(),
        )
    }

    fn shown(&mut self) -> Sent {
        self.pass(true, false)
    }

    fn advance(&mut self, by: Duration) {
        *self.now.lock().unwrap() += by;
    }

    fn wake_in(&self) -> Option<Duration> {
        self.feature.board.wake_in(*self.now.lock().unwrap())
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        self.feature.reply(tag, reply);
    }

    fn event(&mut self, event: UiEvent) {
        self.feature.event(&event);
    }

    fn view(&self) -> BoardView<'_> {
        self.feature.board(&self.cache).expect("a lead is selected")
    }

    fn rows(&self) -> Vec<String> {
        self.view()
            .rows
            .iter()
            .map(|row| row.lane.lane_id.as_str().to_owned())
            .collect()
    }

    fn verdict(&self, lane: &str) -> &'static str {
        match self.feature.board(&self.cache).and_then(|view| {
            view.rows
                .into_iter()
                .find(|row| row.lane.lane_id.as_str() == lane)
                .map(|row| row.attention)
        }) {
            Some(LaneAttention::Unknown) => "unknown",
            Some(LaneAttention::None) => "none",
            Some(LaneAttention::Items { .. }) => "items",
            None => "no row",
        }
    }

    fn groups(&self) -> Vec<(String, bool)> {
        self.view()
            .attention
            .groups()
            .map(|view| (view.group.lane.as_str().to_owned(), view.stale))
            .collect()
    }

    fn tree_of(&self, lane: &str) -> Option<TreeView<'_>> {
        self.view()
            .rows
            .into_iter()
            .find(|row| row.lane.lane_id.as_str() == lane)
            .and_then(|row| row.tree)
    }

    fn nodes_of(&self, lane: &str) -> Vec<String> {
        match self.tree_of(lane) {
            Some(TreeView::Loaded { nodes, .. }) => {
                nodes.iter().map(|node| node.task_id.clone()).collect()
            }
            other => panic!("the tree of {lane} is not loaded: {other:?}"),
        }
    }

    fn expand(&mut self, lane: &str) {
        self.feature.expand_lane(&lane_id(lane));
    }

    /// A lead plan change: the header and the attention are read again.
    fn refetch_attention(&mut self) -> u64 {
        self.event(plan_changed("lead"));
        self.shown().tag(&attention(None))
    }

    /// Answers every read of `sent` with a plain success for the lanes `rows`, whose
    /// attention groups are empty and whose trees are empty.
    fn answer(&mut self, sent: &Sent, rows: &[(&str, u64)]) {
        for (tag, read) in &sent.0 {
            let reply = match read {
                Read::List(..) => lanes(rows.iter().map(|(id, mr)| row(id, *mr)).collect()),
                Read::Header(_) => header_reply(3, 1, 0, 1),
                Read::Attention(..) => attention_reply(
                    rows.iter().map(|(id, mr)| group(id, *mr, 0)).collect(),
                    0,
                    None,
                ),
                Read::Tree(..) => tree_reply(vec![], 1, None),
                Read::Detail(lane) => detail_reply(lane, 1, 1),
            };
            self.reply(*tag, reply);
        }
    }
}

/// The board shown over the lanes `rows`, its first reads answered.
fn loaded(rows: &[(&str, u64)]) -> Rig {
    let mut rig = rig();
    let sent = rig.shown();
    rig.answer(&sent, rows);
    rig
}

fn thread_id(id: &str) -> ThreadId {
    ThreadId::new(id).unwrap()
}

fn lane_id(id: &str) -> LaneId {
    LaneId::new(id).unwrap()
}

fn row(id: &str, revision: u64) -> Value {
    summary(id, "attached", revision)
}

fn zeros() -> Value {
    json!({"pending": 0, "in_progress": 0, "completed": 0, "blocked": 0, "interrupted": 0})
}

fn header_reply(leaves: u32, completed: u32, lane_leaves: u32, revision: u64) -> FeatureReply {
    let mut counts = zeros();
    counts["completed"] = json!(completed);
    counts["pending"] = json!(leaves - completed);
    query_reply(
        json!({"type": "execution", "payload": {"type": "conversation_plan", "payload": {
        "thread": "lead", "plan_id": "plan-1", "revision": revision.to_string(),
        "progress": {"node_count": leaves, "leaf_count": leaves, "leaf_counts": counts,
            "weighted_ppm": zeros()},
        "updated_at_unix_ms": null, "lane_leaves": lane_leaves}}}),
    )
}

fn node(id: &str, parent: Option<&str>, children: u32, link: Option<Value>) -> Value {
    let mut node = json!({"task_id": id, "parent_id": parent, "position": 0, "depth": 0,
        "title": id, "weight": 1, "status": if children > 0 { None } else { Some("pending") },
        "child_count": children, "progress_ppm": zeros()});
    if let Some(link) = link {
        node["link"] = link;
    }
    node
}

fn run_link(run: &str) -> Option<Value> {
    Some(json!({"kind": "run", "run": run}))
}

fn tree_reply(nodes: Vec<Value>, revision: u64, next: Option<&str>) -> FeatureReply {
    query_reply(
        json!({"type": "execution", "payload": {"type": "conversation_plan_tree",
        "payload": {"plan_id": "plan-1", "revision": revision.to_string(),
        "progress": {"node_count": 0, "leaf_count": 0, "leaf_counts": zeros(),
            "weighted_ppm": zeros()},
        "nodes": nodes, "next_cursor": next}}}),
    )
}

fn item(lane: &str, revision: u64, index: usize) -> Value {
    json!({"id": format!("item-{lane}-{index}"), "lane": lane, "lead_thread": "lead",
        "management_revision": revision.to_string(), "revision": "1",
        "kind": {"type": "wake_suppressed", "payload": {"guard_revision": "1"}},
        "since": "1", "summary": "s", "evidence_refs": [], "available_actions": []})
}

fn group(lane: &str, revision: u64, items: usize) -> Value {
    json!({"lane": lane, "management_revision": revision.to_string(),
        "items": (0..items).map(|index| item(lane, revision, index)).collect::<Vec<_>>()})
}

fn unreadable_group(lane: &str) -> Value {
    json!({"lane": lane, "items": [], "unreadable": ["lane"]})
}

fn attention_reply(groups: Vec<Value>, unlisted: u32, next: Option<&str>) -> FeatureReply {
    let mut page = json!({"groups": groups, "unlisted": unlisted});
    if let Some(next) = next {
        page["next_after"] = json!(next);
    }
    query_reply(json!({"type": "lanes", "payload": {"type": "lead_attention", "payload": page}}))
}

fn failed(code: ErrorCode) -> FeatureReply {
    FeatureReply::Query(Err(FeatureError::new("read failed").with_code(code)))
}

fn lane_event(lane: Value) -> UiEvent {
    UiEvent::Lanes(LanesEvent::LaneChanged {
        lane: serde_json::from_value(lane).unwrap(),
        also_for: vec![],
    })
}

fn plan_changed(thread: &str) -> UiEvent {
    UiEvent::Execution(ExecutionEvent::ConversationPlanChanged {
        thread: thread_id(thread),
        revision: Revision(2),
    })
}

fn run_value(id: &str, thread: &str) -> Value {
    json!({"id": id, "thread": thread, "role": "worker", "phase": "running", "revision": "1"})
}

fn run_changed(thread: &str) -> UiEvent {
    UiEvent::Execution(ExecutionEvent::RunChanged {
        run: serde_json::from_value(run_value("run-9", thread)).unwrap(),
    })
}

fn question(requester: &str, target_lead: Option<&str>) -> UiEvent {
    let target = match target_lead {
        Some(lead) => {
            json!({"type": "lead", "payload": {"lead_thread": lead, "lead_run": "run-lead"}})
        }
        None => json!({"type": "user"}),
    };
    let question = serde_json::from_value(json!({
        "id": "q1", "requester": {"run": "run-q", "thread": requester, "root_run": "run-q"},
        "target": target, "management_revision": "1", "routing_revision": "1", "blocking": true,
        "group": {"id": "qgroup-1", "title": "t", "index": 0, "size": 1},
        "heading": "h", "body": "b", "options": [], "revision": "1", "sequence": "1",
        "raised_by": {"actor": "agent", "agent_run_id": "run-q", "surface": "none"}}))
    .unwrap();
    UiEvent::Questions(QuestionsEvent::QuestionChanged { question })
}

fn cache_thread(rig: &mut Rig, id: &str, completed: u32, total: u32) {
    let thread = serde_json::from_value(json!({"id": id, "project": "p", "title": id,
        "state": "idle", "plan_progress": {"completed": completed, "total": total},
        "revision": "1", "updated_at": "1"}))
    .unwrap();
    rig.cache.threads.insert(id.into(), thread);
}

fn cache_run(rig: &mut Rig, id: &str, thread: &str) {
    let run = serde_json::from_value(run_value(id, thread)).unwrap();
    rig.cache.runs.insert(id.into(), run);
}

// U1
#[test]
fn the_header_is_the_leads_plan_and_each_row_is_its_lane_threads_progress() {
    let mut rig = rig();
    cache_thread(&mut rig, "thread-x", 1, 3);
    cache_thread(&mut rig, "thread-y", 4, 5);
    let sent = rig.shown();
    assert_eq!(sent.reads(), [list(None), header(), attention(None)]);
    rig.reply(sent.tag(&list(None)), lanes(vec![row("x", 3), row("y", 4)]));
    rig.reply(sent.tag(&header()), header_reply(6, 2, 4, 1));
    rig.reply(sent.tag(&attention(None)), attention_reply(vec![], 0, None));
    assert_eq!(rig.shown().reads(), []);
    let view = rig.view();
    let HeaderView::Plan { summary, stale, .. } = view.header else {
        panic!("{:?}", view.header);
    };
    assert!(!stale);
    assert!(!view.header.is_no_plan());
    assert_eq!(
        (
            summary.progress.leaf_counts.completed,
            summary.progress.leaf_count,
            summary.lane_leaves
        ),
        (2, 6, 4)
    );
    let progress: Vec<_> = view
        .rows
        .iter()
        .map(|row| row.progress.map(|p| (p.completed, p.total)))
        .collect();
    assert_eq!(progress, [Some((1, 3)), Some((4, 5))]);
    assert!(view.settled);
    rig.expand("x");
    assert_eq!(rig.shown().reads(), [tree("thread-x", None)]);
}

// U2
#[test]
fn a_task_counts_the_run_links_below_it_and_a_link_has_a_phase_only_on_its_own_thread() {
    let mut rig = loaded(&[("x", 3)]);
    cache_run(&mut rig, "run-1", "thread-x");
    cache_run(&mut rig, "run-3", "thread-y");
    rig.expand("x");
    let sent = rig.shown();
    let lane_link = Some(json!({"kind": "lane", "lane": "sub"}));
    rig.reply(
        sent.tag(&tree("thread-x", None)),
        tree_reply(
            vec![
                node("p", None, 4, None),
                node("l1", Some("p"), 0, run_link("run-1")),
                node("l2", Some("p"), 0, run_link("run-2")),
                node("l3", Some("p"), 0, None),
                node("l4", Some("p"), 0, lane_link),
                node("p2", None, 1, None),
                node("l5", Some("p2"), 0, run_link("run-3")),
            ],
            1,
            None,
        ),
    );
    let Some(TreeView::Loaded { nodes, .. }) = rig.tree_of("x") else {
        panic!("loaded");
    };
    let counts: Vec<u32> = ["p", "l3", "l4", "p2"]
        .iter()
        .map(|task| subtree_runs(nodes, task))
        .collect();
    assert_eq!(counts, [2, 0, 0, 1]);
    let thread = thread_id("thread-x");
    let phase = |run: &str| link_phase(&rig.cache, &thread, &RunId::new(run).unwrap());
    assert_eq!(
        phase("run-1"),
        Some(workbench_protocol::views::RunPhase::Running)
    );
    assert_eq!(phase("run-2"), None);
    assert_eq!(phase("run-3"), None);
}

// U3
#[test]
fn a_run_strip_is_the_cached_runs_of_the_lane_thread_before_any_expansion() {
    let mut rig = loaded(&[("x", 3), ("y", 4)]);
    cache_run(&mut rig, "r0", "lead");
    cache_run(&mut rig, "r1", "thread-x");
    cache_run(&mut rig, "r2", "thread-x");
    cache_run(&mut rig, "r3", "thread-y");
    let strips: Vec<Vec<&str>> = rig
        .view()
        .rows
        .iter()
        .map(|row| row.runs.iter().map(|run| run.id.as_str()).collect())
        .collect();
    assert_eq!(strips, [vec!["r1", "r2"], vec!["r3"]]);
    let lead: Vec<&str> = run_strip(&rig.cache, &thread_id("lead"))
        .iter()
        .map(|run| run.id.as_str())
        .collect();
    assert_eq!(lead, ["r0"]);
    // No run is listed for the board: `read_of` refuses any other query.
    assert_eq!(rig.shown().reads(), []);
}

/// The lead's list, header, attention and the tree of lane x, all unanswered.
fn four_in_flight() -> (Rig, Vec<(u64, Read)>) {
    let mut rig = rig();
    let mut sent = rig.shown().0;
    rig.reply(sent.remove(0).0, lanes(vec![row("x", 3)]));
    rig.expand("x");
    sent.extend(rig.shown().0);
    rig.advance(BOARD_TICK);
    sent.extend(rig.shown().0);
    let reads: Vec<Read> = sent.iter().map(|(_, read)| read.clone()).collect();
    assert_eq!(
        reads,
        [
            header(),
            attention(None),
            tree("thread-x", None),
            list(None)
        ]
    );
    (rig, sent)
}

fn answer_as_lead(rig: &mut Rig, sent: &[(u64, Read)]) {
    for (tag, read) in sent {
        let reply = match read {
            Read::List(..) => lanes(vec![row("x", 3)]),
            Read::Header(_) => header_reply(6, 2, 4, 1),
            Read::Attention(..) => attention_reply(vec![group("x", 3, 1)], 0, None),
            Read::Tree(..) => tree_reply(vec![node("l1", None, 0, None)], 1, None),
            Read::Detail(_) => unreachable!("no lane is held here"),
        };
        rig.reply(*tag, reply);
    }
}

// U4
#[test]
fn nothing_asked_for_one_lead_is_applied_to_another_or_after_coming_back() {
    let (mut rig, old) = four_in_flight();
    rig.selection.thread = Some(thread_id("other"));
    let sent = rig.shown();
    assert_eq!(
        sent.reads(),
        [
            Read::List("other".into(), None),
            Read::Header("other".into()),
            Read::Attention("other".into(), None)
        ]
    );
    answer_as_lead(&mut rig, &old);
    let view = rig.view();
    assert_eq!(view.lead.as_str(), "other");
    assert!(view.rows.is_empty());
    assert!(matches!(view.header, HeaderView::Unknown));
    assert_eq!(view.attention.fetched, 0);
    assert_eq!(view.attention.groups().count(), 0);

    let (mut rig, old) = four_in_flight();
    rig.selection.thread = Some(thread_id("other"));
    rig.shown();
    rig.selection.thread = Some(thread_id("lead"));
    let back = rig.shown();
    assert_eq!(back.reads(), [list(None), header(), attention(None)]);
    answer_as_lead(&mut rig, &old);
    assert!(rig.view().rows.is_empty());
    assert!(matches!(rig.view().header, HeaderView::Unknown));
    assert_eq!(rig.groups(), []);
    rig.answer(&back, &[("x", 3)]);
    assert_eq!(rig.rows(), ["x"]);
    assert_eq!(rig.verdict("x"), "none");
}

// U5
#[test]
fn a_collapsed_tree_takes_no_answer_and_a_new_expansion_only_its_own() {
    let mut rig = loaded(&[("x", 3)]);
    let linked = || tree_reply(vec![node("l1", None, 0, run_link("run-1"))], 1, None);
    rig.expand("x");
    let first = rig.shown().tag(&tree("thread-x", None));
    rig.feature.collapse_lane(&lane_id("x"));
    rig.expand("x");
    let second = rig.shown().tag(&tree("thread-x", None));
    rig.reply(first, linked());
    assert!(matches!(rig.tree_of("x"), Some(TreeView::Loading)));
    rig.reply(second, tree_reply(vec![node("l1", None, 0, None)], 1, None));
    let Some(TreeView::Loaded { nodes, .. }) = rig.tree_of("x") else {
        panic!("loaded");
    };
    assert_eq!(subtree_runs(nodes, "l1"), 0);

    rig.event(run_changed("thread-x"));
    let third = rig.shown().tag(&tree("thread-x", None));
    rig.feature.collapse_lane(&lane_id("x"));
    rig.reply(third, linked());
    assert!(rig.tree_of("x").is_none());
}

// U6
#[test]
fn events_during_a_read_make_one_follow_up_and_a_walk_keeps_its_cursor() {
    let mut rig = rig();
    let sent = rig.shown();
    rig.reply(sent.tag(&list(None)), lanes(vec![row("x", 3)]));
    rig.reply(sent.tag(&attention(None)), attention_reply(vec![], 0, None));
    for _ in 0..5 {
        rig.event(plan_changed("lead"));
    }
    let after = rig.shown();
    assert_eq!(after.reads(), [attention(None)]);
    rig.reply(sent.tag(&header()), header_reply(3, 1, 0, 1));
    let again = rig.shown();
    assert_eq!(again.reads(), [header()]);
    rig.answer(&after, &[("x", 3)]);
    rig.answer(&again, &[("x", 3)]);
    let rest = rig.shown();
    rig.answer(&rest, &[("x", 3)]);
    assert_eq!(rig.shown().reads(), []);

    let page = |id: &str, next: Option<&str>| tree_reply(vec![node(id, None, 0, None)], 1, next);
    rig.expand("x");
    let first = rig.shown().tag(&tree("thread-x", None));
    rig.reply(first, page("n1", Some("c1")));
    rig.event(run_changed("thread-x"));
    let second = rig.shown();
    assert_eq!(second.reads(), [tree("thread-x", Some("c1"))]);
    rig.reply(second.0[0].0, page("n2", Some("c2")));
    let third = rig.shown();
    assert_eq!(third.reads(), [tree("thread-x", Some("c2"))]);
    rig.reply(third.0[0].0, page("n3", None));
    assert_eq!(rig.nodes_of("x"), ["n1", "n2", "n3"]);
    let fresh = rig.shown();
    assert_eq!(fresh.reads(), [tree("thread-x", None)]);
    rig.reply(fresh.0[0].0, page("n1", None));
    assert_eq!(rig.shown().reads(), []);
}

// U7
#[test]
fn a_shown_level_is_read_on_the_tick_and_a_second_level_never_postpones_it() {
    let second = Duration::from_secs(1);
    let rows = [("x", 3)];
    let mut rig = loaded(&rows);
    rig.expand("x");
    let sent = rig.shown();
    rig.answer(&sent, &rows);
    rig.advance(second);
    assert_eq!(rig.shown().reads(), []);
    assert_eq!(rig.wake_in(), Some(9 * second));

    rig.advance(8 * second);
    let sent = rig.pass(true, true);
    assert_eq!(sent.reads(), [attention(None)]);
    assert_eq!(rig.wake_in(), Some(second));
    rig.answer(&sent, &rows);
    rig.advance(second);
    let everything = [
        list(None),
        header(),
        tree("thread-x", None),
        attention(None),
    ];
    let sent = rig.pass(true, true);
    assert_eq!(sent.reads(), everything);
    rig.answer(&sent, &rows);

    assert_eq!(rig.pass(false, false).reads(), []);
    assert_eq!(rig.wake_in(), None);
    rig.advance(60 * second);
    assert_eq!(rig.pass(false, false).reads(), []);
    let sent = rig.shown();
    assert_eq!(sent.reads(), everything);
    rig.answer(&sent, &rows);

    let sent = rig.pass(false, true);
    assert_eq!(sent.reads(), [attention(None)]);
    rig.answer(&sent, &rows);
    rig.advance(BOARD_TICK);
    let sent = rig.pass(false, true);
    assert_eq!(sent.reads(), [attention(None)]);
    rig.answer(&sent, &rows);

    rig.minimized = true;
    rig.advance(BOARD_TICK);
    assert_eq!(rig.pass(true, true).reads(), []);
    assert_eq!(rig.wake_in(), None);
}

// U8
#[test]
fn an_equal_revision_is_taken_and_an_incomplete_walk_is_never_shown() {
    let rows = [("x", 3)];
    let mut rig = loaded(&rows);
    rig.expand("x");
    let first = rig.shown().tag(&tree("thread-x", None));
    rig.reply(
        first,
        tree_reply(vec![node("l1", None, 0, run_link("run-1"))], 5, None),
    );
    rig.advance(BOARD_TICK);
    let sent = rig.shown();
    rig.reply(sent.tag(&list(None)), lanes(vec![row("x", 3)]));
    rig.reply(sent.tag(&header()), header_reply(3, 1, 2, 5));
    rig.reply(
        sent.tag(&tree("thread-x", None)),
        tree_reply(vec![node("l1", None, 0, None)], 5, None),
    );
    let Some(TreeView::Loaded { nodes, .. }) = rig.tree_of("x") else {
        panic!("loaded");
    };
    assert_eq!(subtree_runs(nodes, "l1"), 0);
    rig.event(plan_changed("lead"));
    let head = rig.shown().tag(&header());
    rig.reply(head, header_reply(3, 1, 1, 5));
    let HeaderView::Plan { summary, .. } = rig.view().header else {
        panic!("a plan");
    };
    assert_eq!(summary.lane_leaves, 1);

    // A page of another revision, or a conflict, starts the walk over.
    for broken in [
        tree_reply(vec![node("n2", None, 0, None)], 7, None),
        failed(ErrorCode::Conflict),
    ] {
        rig.event(run_changed("thread-x"));
        let first = rig.shown().tag(&tree("thread-x", None));
        rig.reply(
            first,
            tree_reply(vec![node("n1", None, 0, None)], 6, Some("c1")),
        );
        let second = rig.shown().tag(&tree("thread-x", Some("c1")));
        rig.reply(second, broken);
        assert_eq!(rig.nodes_of("x"), ["l1"]);
        let again = rig.shown();
        assert_eq!(again.trees(), [tree("thread-x", None)]);
        rig.reply(
            again.tag(&tree("thread-x", None)),
            tree_reply(vec![node("l1", None, 0, None)], 7, None),
        );
    }

    rig.event(run_changed("thread-x"));
    let first = rig.shown().tag(&tree("thread-x", None));
    rig.reply(
        first,
        tree_reply(vec![node("n1", None, 0, None)], 8, Some("c1")),
    );
    let second = rig.shown().tag(&tree("thread-x", Some("c1")));
    rig.reply(second, failed(ErrorCode::StorageUnavailable));
    let Some(TreeView::Loaded {
        nodes,
        stale,
        error,
    }) = rig.tree_of("x")
    else {
        panic!("the last complete tree is kept");
    };
    assert_eq!(nodes[0].task_id, "l1");
    assert!(stale);
    assert_eq!(error, Some("read failed"));
    assert_eq!(rig.shown().reads(), []);
}

// U9
#[test]
fn nothing_needs_attention_only_for_a_current_valid_empty_group() {
    let mut rig = rig();
    let sent = rig.shown();
    rig.reply(
        sent.tag(&list(None)),
        lanes(vec![row("x", 3), row("y", 4), row("z", 2)]),
    );
    rig.reply(sent.tag(&header()), header_reply(3, 1, 0, 1));
    let page = |x: Value| attention_reply(vec![x, group("y", 4, 2)], 1, Some("c"));
    rig.reply(sent.tag(&attention(None)), page(group("x", 3, 0)));
    assert_eq!(
        ["x", "y", "z"].map(|lane| rig.verdict(lane)),
        ["none", "items", "unknown"]
    );
    let summary = rig.view().attention;
    assert_eq!(
        (summary.fetched, summary.more, summary.unlisted),
        (2, true, 1)
    );

    let mut stalled = group("x", 3, 0);
    stalled["unreadable"] = json!(["stall"]);
    let mut full = group("x", 3, 16);
    full["more"] = json!(true);
    for (x, expected) in [
        (group("x", 2, 0), "unknown"),
        (stalled, "items"),
        (full, "items"),
        (unreadable_group("x"), "unknown"),
    ] {
        let tag = rig.refetch_attention();
        rig.reply(tag, page(x));
        assert_eq!(rig.verdict("x"), expected);
    }

    rig.event(lane_event(row("y", 4)));
    assert_eq!(rig.verdict("y"), "unknown");
    let stale = rig
        .view()
        .attention
        .groups()
        .find(|view| view.group.lane.as_str() == "y")
        .map(|view| (view.stale, view.group.items.len()));
    assert_eq!(stale, Some((true, 2)));
}

// U10
#[test]
fn a_later_attention_page_belongs_to_the_first_page_it_continues() {
    let mut rig = rig();
    let sent = rig.shown();
    rig.reply(
        sent.tag(&list(None)),
        lanes(vec![row("v", 1), row("w", 1), row("x", 3)]),
    );
    rig.reply(sent.tag(&header()), header_reply(3, 1, 0, 1));
    let first = || attention_reply(vec![group("x", 3, 2)], 0, Some("c"));
    let second = || attention_reply(vec![group("v", 1, 1), group("w", 1, 0)], 0, None);
    rig.reply(sent.tag(&attention(None)), first());
    assert_eq!(rig.verdict("w"), "unknown");

    rig.feature.show_more_attention();
    let more = rig.shown();
    assert_eq!(more.reads(), [attention(Some("c"))]);
    rig.reply(more.0[0].0, second());
    assert_eq!(rig.verdict("w"), "none");
    assert_eq!(rig.view().attention.fetched, 3);
    assert!(!rig.view().attention.more);
    rig.feature.show_more_attention();
    assert_eq!(rig.shown().reads(), []);

    let tag = rig.refetch_attention();
    rig.reply(tag, first());
    assert_eq!(rig.verdict("w"), "unknown");
    assert_eq!(rig.view().attention.fetched, 2);

    rig.feature.show_more_attention();
    let more = rig.shown().tag(&attention(Some("c")));
    rig.event(plan_changed("lead"));
    assert_eq!(rig.shown().reads(), []);
    rig.reply(more, second());
    assert_eq!(rig.verdict("w"), "none");
    let again = rig.shown();
    assert_eq!(again.reads(), [attention(None)]);

    rig.reply(again.0[0].0, first());

    // More lanes asked for while the first page is read again follow its answer.
    let tag = rig.refetch_attention();
    rig.feature.show_more_attention();
    rig.reply(tag, first());
    assert_eq!(rig.shown().reads(), [attention(Some("c"))]);
}

// U11
#[test]
fn a_change_for_one_lane_stales_its_group_also_in_the_answer_in_flight() {
    let rows = [("x", 3), ("y", 4)];
    let mut rig = loaded(&rows);
    let tag = rig.refetch_attention();
    rig.event(lane_event(row("x", 3)));
    rig.reply(
        tag,
        attention_reply(vec![group("x", 3, 0), group("y", 4, 0)], 0, None),
    );
    assert_eq!(rig.verdict("x"), "unknown");
    assert_eq!(rig.verdict("y"), "none");
    let next = rig.shown();
    rig.answer(&next, &rows);
    assert_eq!(rig.verdict("x"), "none");
}

// U11
#[test]
fn a_question_from_a_lane_that_cannot_be_told_stales_every_group() {
    let mut rig = rig();
    let sent = rig.shown();
    let groups = || attention_reply(vec![group("w", 1, 0), group("x", 3, 0)], 0, None);
    rig.reply(sent.tag(&header()), header_reply(3, 1, 0, 1));
    rig.reply(sent.tag(&attention(None)), groups());
    let in_flight = rig.refetch_attention();
    rig.event(question("thread-w", None));
    assert_eq!(rig.groups(), [("w".into(), true), ("x".into(), true)]);
    rig.reply(in_flight, groups());
    assert_eq!(rig.groups(), [("w".into(), true), ("x".into(), true)]);
    let again = rig.shown();
    assert_eq!(again.reads(), [attention(None)]);
    rig.reply(sent.tag(&list(None)), lanes(vec![row("w", 1), row("x", 3)]));
    assert_eq!(rig.verdict("w"), "unknown");
    rig.reply(again.0[0].0, groups());
    assert_eq!(rig.verdict("w"), "none");
}

// U12
#[test]
fn a_failed_read_leaves_every_lane_unknown_until_a_first_page_succeeds() {
    let rows = [("x", 3), ("y", 4)];
    let mut rig = loaded(&rows);
    let verdicts = |rig: &Rig| ["x", "y"].map(|lane| rig.verdict(lane));
    assert_eq!(verdicts(&rig), ["none", "none"]);

    let tag = rig.refetch_attention();
    rig.reply(tag, failed(ErrorCode::StorageUnavailable));
    assert_eq!(verdicts(&rig), ["unknown", "unknown"]);
    assert_eq!(rig.groups(), [("x".into(), true), ("y".into(), true)]);
    assert_eq!(rig.view().attention.failure, Some("read failed"));
    let tag = rig.refetch_attention();
    assert_eq!(verdicts(&rig), ["unknown", "unknown"]);
    rig.reply(
        tag,
        attention_reply(vec![group("x", 3, 0), group("y", 4, 0)], 0, None),
    );
    assert_eq!(verdicts(&rig), ["none", "none"]);
    assert_eq!(rig.view().attention.failure, None);

    let tag = rig.refetch_attention();
    rig.reply(tag, failed(ErrorCode::Conflict));
    assert_eq!(verdicts(&rig), ["unknown", "unknown"]);
    let again = rig.shown();
    assert_eq!(again.reads(), [attention(None)]);
    assert_eq!(verdicts(&rig), ["unknown", "unknown"]);
    rig.answer(&again, &rows);
    assert_eq!(verdicts(&rig), ["none", "none"]);

    rig.advance(BOARD_TICK);
    let sent = rig.shown();
    assert_eq!(sent.reads(), [list(None), attention(None)]);
    rig.reply(sent.tag(&list(None)), failed(ErrorCode::StorageUnavailable));
    rig.reply(
        sent.tag(&attention(None)),
        attention_reply(vec![group("x", 3, 0), group("y", 4, 0)], 0, None),
    );
    assert_eq!(verdicts(&rig), ["unknown", "unknown"]);
    assert_eq!(rig.view().lanes_failure, Some("read failed"));
    rig.advance(BOARD_TICK);
    let retry = rig.shown();
    assert_eq!(verdicts(&rig), ["unknown", "unknown"]);
    rig.answer(&retry, &rows);
    assert_eq!(verdicts(&rig), ["none", "none"]);
}

// U12
#[test]
fn a_failed_header_read_keeps_the_last_summary_as_stale() {
    let mut rig = loaded(&[("x", 3)]);
    rig.event(plan_changed("lead"));
    let tag = rig.shown().tag(&header());
    rig.reply(tag, failed(ErrorCode::StorageUnavailable));
    assert!(matches!(
        rig.view().header,
        HeaderView::Plan { stale: true, .. }
    ));
}

// U13 (i), (vi)
#[test]
fn a_list_read_before_a_lane_left_or_changed_is_not_applied() {
    let rows = [("x", 3), ("y", 4)];
    let mut rig = loaded(&rows);
    rig.advance(BOARD_TICK);
    let old = rig.shown();
    let mut moved = row("x", 4);
    moved["lead_thread_id"] = json!("other");
    rig.event(lane_event(moved));
    assert_eq!(rig.rows(), ["y"]);
    rig.reply(old.tag(&list(None)), lanes(vec![row("x", 3), row("y", 4)]));
    assert_eq!(rig.rows(), ["y"]);
    assert_eq!(rig.shown().reads(), [list(None)]);

    let mut rig = loaded(&rows);
    rig.advance(BOARD_TICK);
    let old = rig.shown();
    rig.event(lane_event(row("x", 4)));
    rig.reply(old.tag(&list(None)), lanes(vec![row("x", 3), row("y", 4)]));
    assert!(matches!(
        rig.view().header,
        HeaderView::Plan { stale: true, .. }
    ));
    rig.reply(old.tag(&header()), header_reply(9, 9, 0, 1));
    rig.reply(old.tag(&attention(None)), attention_reply(vec![], 0, None));
    assert!(matches!(
        rig.view().header,
        HeaderView::Plan { stale: true, .. }
    ));
    let fresh = rig.shown();
    assert_eq!(fresh.reads(), [list(None), header(), attention(None)]);
    // The lane is still held at revision 4: a group of that revision is current.
    rig.reply(
        fresh.tag(&attention(None)),
        attention_reply(vec![group("x", 4, 0), group("y", 4, 0)], 0, None),
    );
    assert_eq!(rig.verdict("x"), "none");
}

// U13 (ii), (v)
#[test]
fn a_new_revision_voids_the_tree_read_and_stales_the_tree() {
    for by_event in [false, true] {
        let mut rig = loaded(&[("x", 3)]);
        rig.expand("x");
        let sent = rig.shown();
        rig.answer(&sent, &[("x", 3)]);
        rig.advance(BOARD_TICK);
        let old = rig.shown();
        if by_event {
            rig.event(lane_event(row("x", 4)));
            // The row still shows the old revision: its tree is not asked for.
            rig.reply(
                old.tag(&tree("thread-x", None)),
                tree_reply(vec![], 9, None),
            );
            rig.reply(old.tag(&list(None)), lanes(vec![row("x", 3)]));
            rig.reply(old.tag(&header()), header_reply(3, 1, 0, 1));
            rig.reply(old.tag(&attention(None)), attention_reply(vec![], 0, None));
            let fresh = rig.shown();
            assert_eq!(fresh.reads(), [list(None), header(), attention(None)]);
            rig.reply(fresh.tag(&list(None)), lanes(vec![row("x", 4)]));
        } else {
            rig.reply(old.tag(&list(None)), lanes(vec![row("x", 4)]));
            rig.reply(old.tag(&header()), header_reply(3, 1, 0, 1));
            rig.reply(old.tag(&attention(None)), attention_reply(vec![], 0, None));
            rig.reply(
                old.tag(&tree("thread-x", None)),
                tree_reply(vec![], 9, None),
            );
        }
        assert!(matches!(
            rig.tree_of("x"),
            Some(TreeView::Loaded { stale: true, .. })
        ));
        assert!(matches!(
            rig.view().header,
            HeaderView::Plan { stale: true, .. }
        ));
        assert_eq!(rig.shown().trees(), [tree("thread-x", None)]);
    }
}

// U13 (iii)
#[test]
fn a_lane_a_complete_list_lacks_leaves_with_its_group_and_voids_the_attention_read() {
    let rows = [("x", 3), ("y", 4)];
    let mut rig = loaded(&rows);
    rig.advance(BOARD_TICK);
    let old = rig.shown();
    rig.reply(old.tag(&list(None)), lanes(vec![row("x", 3)]));
    rig.reply(
        old.tag(&attention(None)),
        attention_reply(vec![group("x", 3, 1), group("y", 4, 1)], 0, None),
    );
    assert_eq!(rig.rows(), ["x"]);
    assert_eq!(rig.groups(), [("x".into(), false)]);
    assert_eq!(rig.shown().reads(), [attention(None)]);
}

// U13 (iv)
#[test]
fn an_incomplete_list_is_no_departure_and_asks_no_tree_for_a_lane_it_lacks() {
    let rows = [("w", 1), ("x", 3)];
    let mut rig = loaded(&rows);
    rig.expand("w");
    let sent = rig.shown();
    rig.answer(&sent, &rows);

    rig.advance(BOARD_TICK);
    let sent = rig.shown();
    rig.reply(sent.tag(&list(None)), lanes_then(vec![row("x", 3)], "c"));
    rig.reply(sent.tag(&header()), header_reply(3, 1, 0, 1));
    rig.reply(
        sent.tag(&attention(None)),
        attention_reply(vec![group("w", 1, 1), group("x", 3, 0)], 0, None),
    );
    rig.reply(
        sent.tag(&tree("thread-w", None)),
        tree_reply(vec![], 1, None),
    );
    assert_eq!(rig.groups(), [("w".into(), false), ("x".into(), false)]);
    rig.event(run_changed("thread-w"));
    assert_eq!(rig.shown().reads(), []);
    rig.advance(BOARD_TICK);
    let sent = rig.shown();
    assert_eq!(sent.trees(), []);
    rig.reply(sent.tag(&list(None)), lanes_then(vec![row("x", 3)], "c"));

    rig.feature.show_more_lanes();
    let more = rig.shown();
    assert_eq!(more.reads(), [list(Some("c"))]);
    rig.reply(more.0[0].0, lanes(vec![row("w", 1)]));
    assert_eq!(rig.shown().reads(), [tree("thread-w", None)]);
}

// U13 (vii)
#[test]
fn a_complete_list_read_before_a_lane_joined_does_not_make_it_leave() {
    let mut rig = loaded(&[("x", 3)]);
    rig.advance(BOARD_TICK);
    let old = rig.shown();
    rig.reply(old.tag(&header()), header_reply(3, 1, 0, 1));
    rig.reply(old.tag(&attention(None)), attention_reply(vec![], 0, None));
    rig.event(lane_event(row("w", 1)));
    let groups = || attention_reply(vec![group("w", 1, 0), group("x", 3, 0)], 0, None);
    let fresh = rig.shown();
    assert_eq!(fresh.reads(), [header(), attention(None)]);
    rig.reply(fresh.tag(&attention(None)), groups());
    rig.reply(old.tag(&list(None)), lanes(vec![row("x", 3)]));
    assert_eq!(rig.groups(), [("w".into(), false), ("x".into(), false)]);
    let again = rig.shown();
    assert_eq!(again.reads(), [list(None)]);
    rig.reply(again.0[0].0, lanes(vec![row("w", 1), row("x", 3)]));
    assert_eq!(rig.verdict("w"), "none");
}

// U13 (viii)
#[test]
fn a_new_lane_thread_drops_the_old_tree_and_is_asked_only_once_its_row_shows_it() {
    let mut rig = loaded(&[("x", 3)]);
    rig.expand("x");
    let sent = rig.shown();
    rig.answer(&sent, &[("x", 3)]);
    let mut moved = row("x", 4);
    moved["thread_id"] = json!("thread-x2");
    rig.event(lane_event(moved.clone()));
    assert!(matches!(rig.tree_of("x"), Some(TreeView::Loading)));
    let sent = rig.shown();
    assert_eq!(sent.reads(), [list(None), header(), attention(None)]);
    rig.reply(sent.tag(&list(None)), lanes(vec![moved]));
    assert_eq!(rig.shown().reads(), [tree("thread-x2", None)]);
}

// U14
#[test]
fn one_list_read_at_a_time_and_a_refresh_reads_the_loaded_pages_again() {
    let first = || lanes_then(vec![row("x", 3)], "c");
    let second = || lanes(vec![row("y", 4)]);
    let mut rig = rig();
    let sent = rig.shown();
    for _ in 0..3 {
        rig.advance(BOARD_TICK);
        assert_eq!(rig.shown().reads(), []);
    }
    rig.reply(sent.tag(&list(None)), first());
    assert!(rig.view().more_lanes);
    // The ticks that passed meanwhile ask for one read from the top.
    let sent = rig.shown();
    assert_eq!(sent.reads(), [list(None)]);
    rig.reply(sent.0[0].0, first());
    rig.feature.show_more_lanes();
    let sent = rig.shown();
    assert_eq!(sent.reads(), [list(Some("c"))]);
    rig.advance(BOARD_TICK);
    assert!(!rig.shown().reads().contains(&list(None)));
    rig.reply(sent.0[0].0, second());
    assert_eq!(rig.rows(), ["x", "y"]);

    // The refresh: page one, then page two.
    let sent = rig.shown();
    assert_eq!(sent.reads(), [list(None)]);
    rig.reply(sent.0[0].0, first());
    let next = rig.shown();
    assert_eq!(next.reads(), [list(Some("c"))]);
    for _ in 0..3 {
        rig.event(lane_event(row("x", 3)));
        assert!(!rig.shown().reads().contains(&list(None)));
    }
    rig.reply(next.0[0].0, second());
    assert_eq!(rig.shown().reads(), [list(None)]);
}

/// Two pages of lanes loaded, and a refresh of them just sent.
fn refreshing_two_pages() -> (Rig, u64) {
    let mut rig = rig();
    let sent = rig.shown();
    rig.reply(sent.tag(&list(None)), lanes_then(vec![row("x", 3)], "c"));
    rig.reply(sent.tag(&header()), header_reply(3, 1, 0, 1));
    rig.reply(sent.tag(&attention(None)), attention_reply(vec![], 0, None));
    rig.feature.show_more_lanes();
    let more = rig.shown().tag(&list(Some("c")));
    rig.reply(more, lanes(vec![row("y", 4)]));
    rig.advance(BOARD_TICK);
    let tick = rig.shown();
    let first = tick.tag(&list(None));
    rig.reply(tick.tag(&header()), header_reply(3, 1, 0, 1));
    rig.reply(
        tick.tag(&attention(None)),
        attention_reply(vec![group("x", 3, 0)], 0, None),
    );
    (rig, first)
}

/// Page one succeeds and page two conflicts.
fn conflict_on_page_two(rig: &mut Rig, first: u64) {
    rig.reply(first, lanes_then(vec![row("x", 3)], "c"));
    let second = rig.shown().tag(&list(Some("c")));
    rig.reply(second, failed(ErrorCode::Conflict));
}

// U14
#[test]
fn a_whole_refresh_restarts_at_most_once_after_a_conflict() {
    let (mut rig, first) = refreshing_two_pages();
    conflict_on_page_two(&mut rig, first);
    assert_eq!(rig.verdict("x"), "unknown");
    assert_eq!(rig.view().lanes_failure, None);
    let restart = rig.shown();
    assert_eq!(restart.reads(), [list(None)]);
    conflict_on_page_two(&mut rig, restart.0[0].0);
    assert_eq!(rig.view().lanes_failure, Some("read failed"));
    assert_eq!(rig.verdict("x"), "unknown");
    for _ in 0..3 {
        assert_eq!(rig.shown().reads(), []);
    }

    // The next tick is a new refresh, with its own restart.
    rig.advance(BOARD_TICK);
    let first = rig.shown().tag(&list(None));
    conflict_on_page_two(&mut rig, first);
    assert_eq!(rig.view().lanes_failure, None);
    let restart = rig.shown().tag(&list(None));
    rig.reply(restart, lanes_then(vec![row("x", 3)], "c"));
    let second = rig.shown().tag(&list(Some("c")));
    rig.reply(second, lanes_then(vec![row("y", 4)], "d"));
    // A completed walk clears the count: a later conflict gets its own restart.
    rig.feature.show_more_lanes();
    let third = rig.shown().tag(&list(Some("d")));
    rig.reply(third, failed(ErrorCode::Conflict));
    assert_eq!(rig.view().lanes_failure, None);
    assert!(rig.shown().reads().contains(&list(None)));
}

fn answered(rig: &mut Rig, sent: &Sent) -> Vec<Read> {
    let rows = [("x", 3), ("y", 4)];
    rig.answer(sent, &rows);
    sent.reads()
}

// U15
#[test]
fn events_mark_only_the_reads_they_can_have_changed() {
    let rows = [("x", 3), ("y", 4)];
    let mut rig = loaded(&rows);
    rig.expand("x");
    let sent = rig.shown();
    rig.answer(&sent, &rows);
    let mut on = |event: UiEvent| {
        rig.event(event);
        let sent = rig.shown();
        let stale: Vec<String> = rig
            .groups()
            .into_iter()
            .filter(|(_, stale)| *stale)
            .map(|(lane, _)| lane)
            .collect();
        (answered(&mut rig, &sent), stale)
    };
    let just_attention = vec![attention(None)];
    let both = vec!["x".to_owned(), "y".to_owned()];
    for target in ["lead", "thread-x"] {
        assert_eq!(
            on(question("thread-q", Some(target))),
            (just_attention.clone(), both.clone())
        );
    }
    assert_eq!(
        on(question("thread-x", None)),
        (just_attention.clone(), vec!["x".to_owned()])
    );
    assert_eq!(
        on(question("thread-q", None)),
        (just_attention.clone(), both)
    );
    // Addressed to another lead by a thread that is none of ours.
    assert_eq!(
        on(question("thread-q", Some("elsewhere"))),
        (vec![], vec![])
    );
    assert_eq!(
        on(plan_changed("thread-y")),
        (just_attention.clone(), vec![])
    );
    assert_eq!(
        on(plan_changed("lead")),
        (vec![header(), attention(None)], vec![])
    );
    assert_eq!(
        on(plan_changed("thread-x")),
        (vec![tree("thread-x", None), attention(None)], vec![])
    );
    assert_eq!(on(plan_changed("elsewhere")), (vec![], vec![]));
    assert_eq!(
        on(run_changed("thread-x")),
        (vec![tree("thread-x", None)], vec![])
    );
    assert_eq!(on(run_changed("thread-y")), (vec![], vec![]));
    let output = UiEvent::Execution(ExecutionEvent::ShellJobOutput {
        thread: thread_id("thread-x"),
        run: RunId::new("run-9").unwrap(),
        job_uid: "job".into(),
        offset: 0,
        chunk: "c".into(),
    });
    assert_eq!(on(output), (vec![], vec![]));
}

// U15
#[test]
fn with_only_decisions_shown_a_plan_change_reads_the_attention_alone() {
    let mut rig = rig();
    let sent = rig.pass(false, true);
    assert_eq!(sent.reads(), [attention(None)]);
    rig.answer(&sent, &[]);
    rig.event(lane_event(row("x", 3)));
    let sent = rig.pass(false, true);
    assert_eq!(sent.reads(), [attention(None)]);
    rig.answer(&sent, &[("x", 3)]);
    rig.event(plan_changed("thread-x"));
    assert_eq!(rig.pass(false, true).reads(), [attention(None)]);
}

// U15
#[test]
fn question_and_execution_events_are_delivered_to_the_lanes_feature() {
    let mut features = Features::default();
    for event in [
        question("thread-q", None),
        plan_changed("lead"),
        run_changed("thread-x"),
    ] {
        let namespace = event.namespace();
        let mut rig = loaded(&[("x", 3)]);
        rig.expand("x");
        let sent = rig.shown();
        rig.answer(&sent, &[("x", 3)]);
        std::mem::swap(features.lanes_mut().unwrap(), &mut rig.feature);
        features.event(&event);
        std::mem::swap(features.lanes_mut().unwrap(), &mut rig.feature);
        assert!(!rig.shown().reads().is_empty(), "{namespace}");
    }
}

// U16
#[test]
fn a_replaced_projection_forgets_the_reads_and_keeps_the_commands() {
    let (mut rig, old) = four_in_flight();
    let command = rig.feature.tag(Pending::Command("Lane policy"));
    rig.feature.reset();
    answer_as_lead(&mut rig, &old);
    assert!(rig.view().rows.is_empty());
    assert!(matches!(rig.view().header, HeaderView::Unknown));
    assert_eq!(rig.groups(), []);
    rig.reply(command, ok_command());
    assert_eq!(rig.feature.status, "Lane policy: accepted");

    rig.reads_held = true;
    assert_eq!(rig.shown().reads(), []);
    rig.reads_held = false;
    assert_eq!(rig.shown().reads(), [list(None), header(), attention(None)]);

    rig.selection.thread = Some(thread_id("other"));
    assert_eq!(
        rig.shown().reads(),
        [
            Read::List("other".into(), None),
            Read::Header("other".into()),
            Read::Attention("other".into(), None)
        ]
    );
}

// U17
#[test]
fn a_seventeenth_expansion_collapses_the_oldest() {
    let ids: Vec<String> = (0..=MAX_EXPANDED).map(|n| format!("l{n:02}")).collect();
    let rows: Vec<(&str, u64)> = ids.iter().map(|id| (id.as_str(), 1)).collect();
    let mut rig = loaded(&rows);
    for id in &ids[..MAX_EXPANDED] {
        rig.expand(id);
    }
    let sent = rig.shown();
    assert_eq!(sent.trees().len(), MAX_EXPANDED);
    rig.expand(&ids[MAX_EXPANDED]);
    rig.reply(
        sent.tag(&tree("thread-l00", None)),
        tree_reply(vec![], 1, None),
    );
    assert!(rig.tree_of("l00").is_none());
    assert_eq!(rig.shown().trees(), [tree("thread-l16", None)]);
    assert_eq!(
        rig.view()
            .rows
            .iter()
            .filter(|row| row.tree.is_some())
            .count(),
        MAX_EXPANDED
    );
}

// U18
#[test]
fn a_lane_left_out_as_unreadable_leaves_the_board_and_stays_named() {
    let rows = [("x", 3), ("y", 4)];
    let mut rig = loaded(&rows);
    rig.expand("y");
    let sent = rig.shown();
    rig.answer(&sent, &rows);
    rig.advance(BOARD_TICK);
    let old = rig.shown();
    rig.reply(
        old.tag(&list(None)),
        lanes_with_warning(vec![row("x", 3)], &["y"], 1),
    );
    assert_eq!(rig.rows(), ["x"]);
    assert_eq!(rig.groups(), [("x".into(), false)]);
    assert!(matches!(
        rig.view().header,
        HeaderView::Plan { stale: true, .. }
    ));
    let warning = rig.view().unreadable_lanes.expect("the lanes left out");
    assert_eq!((warning.lane_ids.len(), warning.omitted), (1, 1));
    rig.reply(old.tag(&header()), header_reply(3, 1, 0, 1));
    rig.reply(old.tag(&attention(None)), attention_reply(vec![], 0, None));
    rig.reply(
        old.tag(&tree("thread-y", None)),
        tree_reply(vec![], 1, None),
    );
    let fresh = rig.shown();
    assert_eq!(fresh.reads(), [header(), attention(None)]);
    rig.reply(fresh.tag(&header()), header_reply(3, 1, 0, 1));
    rig.reply(
        fresh.tag(&attention(None)),
        attention_reply(vec![group("x", 3, 0), unreadable_group("y")], 0, None),
    );
    assert_eq!(rig.verdict("x"), "none");
    assert_eq!(rig.verdict("y"), "no row");
    assert_eq!(rig.groups(), [("x".into(), false), ("y".into(), false)]);

    rig.advance(BOARD_TICK);
    let tick = rig.shown();
    assert_eq!(tick.trees(), []);
    rig.reply(tick.tag(&list(None)), lanes(vec![row("x", 3)]));
    assert!(rig.view().unreadable_lanes.is_none());
    rig.advance(BOARD_TICK);
    let failing = rig.shown().tag(&list(None));
    rig.reply(failing, failed(ErrorCode::StorageUnavailable));
    assert_eq!(rig.verdict("x"), "unknown");
}

// ---- The lane details Decisions holds open ---------------------------------------------------

/// The detail of `lane` at management revision `revision`, whose latest report is `seq`.
fn detail_reply(lane: &str, revision: u64, seq: u64) -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lane", "payload": {
        "summary": row(lane, revision),
        "latest_report": {"seq": seq.to_string(), "status": "working", "summary": "s",
            "needs_human": false, "management_revision": revision.to_string(),
            "brief_revision": "1", "created_at": "1"},
        "delivery": {"held": false, "pending_count": 0},
        "attention": []}}}),
    )
}

/// Decisions alone, over the lanes `rows`, its attention answered.
fn decisions_loaded(rows: &[(&str, u64)]) -> Rig {
    let mut rig = rig();
    let sent = rig.pass(false, true);
    assert_eq!(sent.reads(), [attention(None)]);
    rig.answer(&sent, rows);
    rig
}

impl Rig {
    /// One pass in which Decisions is drawn and holds `lanes` open.
    fn holding(&mut self, lanes: &[&str]) -> Sent {
        let lanes: Vec<LaneId> = lanes.iter().map(|lane| lane_id(lane)).collect();
        self.feature.hold_details(DetailHolder::Decisions, &lanes);
        self.pass(false, true)
    }

    /// The report number of the detail held for `lane`, and whether it is doubted.
    fn report(&self, lane: &str) -> Option<(Option<u64>, bool)> {
        self.feature.detail(&lane_id(lane)).map(|held| {
            let seq = held
                .detail
                .and_then(|detail| detail.latest_report.as_ref())
                .map(|report| report.seq.0);
            (seq, held.stale)
        })
    }
}

// Given: Decisions drawn alone over two lanes of the lead
// When: nothing is expanded, then one item of lane a is, and it stays expanded while unanswered
// Then: only the attention is read until the expansion, which reads that lane once
#[test]
fn a_lane_detail_is_read_only_while_decisions_holds_it_and_once_at_a_time() {
    let mut rig = decisions_loaded(&[("a", 1), ("b", 1)]);
    assert_eq!(rig.holding(&[]).reads(), []);
    let sent = rig.holding(&["a"]);
    assert_eq!(sent.reads(), [Read::Detail("a".into())]);
    assert_eq!(rig.holding(&["a"]).reads(), []);
    rig.reply(sent.0[0].0, detail_reply("a", 1, 1));
    assert_eq!(rig.holding(&["a"]).reads(), []);
    assert_eq!(rig.report("a"), Some((Some(1), false)));
}

// Given: a detail read in flight
// When: the item is collapsed and the answer arrives afterwards
// Then: nothing of it is kept, and expanding again reads anew
#[test]
fn a_collapsed_lane_keeps_nothing_of_a_late_answer() {
    let mut rig = decisions_loaded(&[("a", 1)]);
    let sent = rig.holding(&["a"]);
    assert_eq!(rig.holding(&[]).reads(), []);
    rig.reply(sent.0[0].0, detail_reply("a", 1, 1));
    assert_eq!(rig.report("a"), None);
    assert_eq!(rig.holding(&["a"]).reads(), [Read::Detail("a".into())]);
}

// Given: the detail of report 1 being read
// When: the lane reports again at the same management revision before the answer arrives
// Then: that answer is dropped, one read follows the fresh attention, and report 1 is never held
#[test]
fn a_report_that_changes_during_the_read_is_read_again_and_the_old_answer_dropped() {
    let mut rig = decisions_loaded(&[("a", 1)]);
    let first = rig.holding(&["a"]);
    rig.event(lane_event(row("a", 1)));
    rig.reply(first.0[0].0, detail_reply("a", 1, 1));
    assert_eq!(rig.report("a"), Some((None, true)));
    let sent = rig.holding(&["a"]);
    assert_eq!(
        sent.reads(),
        [attention(None)],
        "the group is stale until read"
    );
    rig.answer(&sent, &[("a", 1)]);
    let second = rig.holding(&["a"]);
    assert_eq!(second.reads(), [Read::Detail("a".into())]);
    rig.reply(second.0[0].0, detail_reply("a", 1, 2));
    assert_eq!(rig.report("a"), Some((Some(2), false)));
    assert_eq!(rig.holding(&["a"]).reads(), []);
}

// Given: a detail read in flight
// When: the lane moves to another management revision
// Then: the answer is not applied
#[test]
fn a_relation_change_voids_the_detail_read() {
    let mut rig = decisions_loaded(&[("a", 1)]);
    let sent = rig.holding(&["a"]);
    rig.event(lane_event(row("a", 2)));
    rig.reply(sent.0[0].0, detail_reply("a", 1, 1));
    assert_eq!(rig.report("a"), Some((None, true)));
}

// Given: a held detail, read
// When: the tick passes while Decisions is drawn, then while it is not
// Then: it is read again only while drawn
#[test]
fn a_held_detail_is_read_on_the_tick_only_while_drawn() {
    let mut rig = decisions_loaded(&[("a", 1)]);
    let sent = rig.holding(&["a"]);
    rig.reply(sent.0[0].0, detail_reply("a", 1, 1));
    rig.advance(BOARD_TICK);
    let sent = rig.holding(&["a"]);
    assert!(
        sent.reads().contains(&Read::Detail("a".into())),
        "{:?}",
        sent.0
    );
    rig.answer(&sent, &[("a", 1)]);
    rig.advance(BOARD_TICK);
    assert!(
        !rig.pass(false, false)
            .reads()
            .contains(&Read::Detail("a".into()))
    );
}

// Given: a first attention page with no lane, then a reset, then another lead
// When: each is asked whether its attention was listed
// Then: it is only after the first page of the current lead
#[test]
fn attention_counts_as_listed_only_from_the_first_page_of_the_lead() {
    let listed = |rig: &Rig| {
        rig.feature
            .attention(&thread_id("lead"))
            .is_some_and(|attention| attention.listed)
    };
    let mut rig = rig();
    let sent = rig.pass(false, true);
    assert!(!listed(&rig));
    rig.answer(&sent, &[]);
    assert!(listed(&rig));
    rig.feature.reset();
    assert!(!listed(&rig));
    let sent = rig.pass(false, true);
    rig.answer(&sent, &[]);
    assert!(listed(&rig));
    rig.selection.thread = Some(thread_id("other"));
    rig.pass(false, true);
    assert!(!listed(&rig));
}

// ---- The lane details the board holds open ---------------------------------------------------

impl Rig {
    /// One pass in which the board is drawn with `lanes` expanded.
    fn expanded(&mut self, lanes: &[&str]) -> Sent {
        let lanes: Vec<LaneId> = lanes.iter().map(|lane| lane_id(lane)).collect();
        self.feature.hold_details(DetailHolder::Board, &lanes);
        self.pass(true, false)
    }
}

/// The tags of the lane details `sent` asked for, with the lanes.
fn details_of(sent: &Sent) -> Vec<(u64, String)> {
    sent.0
        .iter()
        .filter_map(|(tag, read)| match read {
            Read::Detail(lane) => Some((*tag, lane.clone())),
            _ => None,
        })
        .collect()
}

pub(super) fn pull_request_changed(thread: &str) -> UiEvent {
    UiEvent::PullRequests(PullRequestsEvent::PullRequestChanged {
        thread: thread_id(thread),
        pull_request: PullRequestRef {
            provider: "github".into(),
            host: "github.com".into(),
            repository: "o/r".into(),
            number: 1,
        },
        change: PullRequestChange::FactsChanged,
        link_revision: Revision(2),
        transition_seq: Sequence(1),
        notifications: Vec::new(),
    })
}

// Given: the board over two lanes of the lead, one of them expanded
// When: the lane changes, its thread's pull request changes and the tick passes, each more than
//       once while a read is in flight
// Then: the lane is read once on expanding and once after each batch of changes, and the other
//       lane is never read
#[test]
fn an_expanded_lane_is_read_once_and_once_more_after_what_changed_it() {
    let mut rig = loaded(&[("a", 1), ("b", 1)]);
    let first = rig.expanded(&["a"]);
    let [(tag, lane)] = &details_of(&first)[..] else {
        panic!("one detail: {:?}", first.0);
    };
    assert_eq!(lane, "a");
    assert_eq!(details_of(&rig.expanded(&["a"])), []);
    rig.reply(*tag, detail_reply("a", 1, 1));
    rig.answer(&first.without_details(), &[("a", 1), ("b", 1)]);
    assert_eq!(details_of(&rig.expanded(&["a"])), []);

    for change in [
        pull_request_changed("thread-a"),
        lane_event(row("a", 1)),
        pull_request_changed("thread-a"),
    ] {
        rig.event(change);
    }
    let sent = rig.expanded(&["a"]);
    let [(tag, _)] = details_of(&sent)[..] else {
        panic!("one detail: {:?}", sent.0);
    };
    rig.reply(tag, detail_reply("a", 1, 2));
    rig.answer(&sent.without_details(), &[("a", 1), ("b", 1)]);

    rig.advance(BOARD_TICK);
    let tick = rig.expanded(&["a"]);
    assert_eq!(details_of(&tick).len(), 1, "{:?}", tick.0);
}

// Given: a detail read in flight for an expanded lane
// When: the row is collapsed, the lead is switched, or the connection is reset, and the answer
//       arrives afterwards
// Then: nothing of it is kept
#[test]
fn a_late_detail_after_the_row_is_gone_is_not_kept() {
    for leave in ["collapse", "switch", "reset"] {
        let mut rig = loaded(&[("a", 1)]);
        let first = rig.expanded(&["a"]);
        let [(tag, _)] = details_of(&first)[..] else {
            panic!("{leave}: {:?}", first.0);
        };
        match leave {
            "collapse" => {
                rig.expanded(&[]);
            }
            "switch" => {
                rig.selection.thread = Some(thread_id("other"));
                rig.shown();
            }
            _ => rig.feature.reset(),
        }
        rig.reply(tag, detail_reply("a", 1, 1));
        assert!(
            rig.feature
                .detail(&lane_id("a"))
                .is_none_or(|held| held.detail.is_none()),
            "{leave}"
        );
    }
}

// Given: a lane the board has no row for
// When: it is held as expanded
// Then: nothing is asked about it
#[test]
fn a_lane_without_a_row_is_not_asked_about() {
    let mut rig = loaded(&[("a", 1)]);
    assert_eq!(details_of(&rig.expanded(&["gone"])), []);
}

// Given: the detail of an expanded lane being read
// When: the lane reports again at the same management revision before the answer arrives
// Then: that answer is dropped, one more read is made, and the first report is never held
#[test]
fn a_report_that_changes_during_a_board_read_is_read_again() {
    let mut rig = loaded(&[("a", 1)]);
    let first = rig.expanded(&["a"]);
    let [(tag, _)] = details_of(&first)[..] else {
        panic!("{:?}", first.0);
    };
    rig.event(lane_event(row("a", 1)));
    rig.reply(tag, detail_reply("a", 1, 1));
    assert!(
        rig.feature
            .detail(&lane_id("a"))
            .is_some_and(|held| held.detail.is_none() && held.stale)
    );
    let again = rig.expanded(&["a"]);
    let [(tag, _)] = details_of(&again)[..] else {
        panic!("one detail: {:?}", again.0);
    };
    rig.reply(tag, detail_reply("a", 1, 2));
    let held = rig.feature.detail(&lane_id("a")).unwrap();
    assert!(!held.stale);
    let seq = held.detail.unwrap().latest_report.as_ref().unwrap().seq.0;
    assert_eq!(seq, 2);
}

// Given: the detail of the longest expanded of 17 lanes being read
// When: the 17th expansion closes that row and the answer arrives before the next pass
// Then: expanding the lane again shows nothing of the answer and reads it anew
#[test]
fn a_late_detail_of_an_evicted_row_is_not_shown_again() {
    let names: Vec<String> = (0..=MAX_EXPANDED).map(|n| format!("l{n:02}")).collect();
    let rows: Vec<(&str, u64)> = names.iter().map(|name| (name.as_str(), 1)).collect();
    let mut rig = loaded(&rows);
    rig.expand("l00");
    let first = rig.expanded(&["l00"]);
    let [(tag, _)] = details_of(&first)[..] else {
        panic!("{:?}", first.0);
    };
    for name in &names[1..] {
        rig.expand(name);
    }
    assert!(!rig.feature.expanded_lanes().contains(&lane_id("l00")));
    rig.reply(tag, detail_reply("l00", 1, 1));
    let kept: Vec<&str> = names[1..].iter().map(String::as_str).collect();
    rig.expanded(&kept);

    let again = rig.expanded(&["l00"]);
    assert!(
        rig.feature
            .detail(&lane_id("l00"))
            .is_some_and(|held| held.detail.is_none())
    );
    assert_eq!(details_of(&again).len(), 1, "{:?}", again.0);
}

// Given: a lane both the board and Decisions hold open
// When: the board releases it, as a filter that hides its row does, and the tick passes
// Then: it is still read for Decisions, and what was read stays held
#[test]
fn a_lane_the_board_releases_is_still_read_for_decisions() {
    let mut rig = loaded(&[("a", 1)]);
    let pass = |rig: &mut Rig, board: &[&str]| {
        let board: Vec<LaneId> = board.iter().map(|lane| lane_id(lane)).collect();
        rig.feature.hold_details(DetailHolder::Board, &board);
        rig.feature
            .hold_details(DetailHolder::Decisions, &[lane_id("a")]);
        rig.pass(true, true)
    };
    let first = pass(&mut rig, &["a"]);
    let [(tag, _)] = details_of(&first)[..] else {
        panic!("one detail: {:?}", first.0);
    };
    rig.reply(tag, detail_reply("a", 1, 1));
    rig.answer(&first.without_details(), &[("a", 1)]);

    rig.advance(BOARD_TICK);
    let tick = pass(&mut rig, &[]);

    assert_eq!(details_of(&tick).len(), 1, "{:?}", tick.0);
    assert_eq!(rig.report("a"), Some((Some(1), false)));
}
