//! The Agents tab under its filter: what the list, the Finished band and the stacked panes
//! show of the thread's own subagents and of the subagents, at any depth, under the current
//! roots of the lanes it manages, the one-row heading of a pane, and how the tab answers a lane
//! that is closed, waits or changes its root. Lanes are answered by a scripted core, and so
//! are the names of the runs under them; the frames of some tests are saved when
//! `EVORCH_CORE_CLIENT_CAPTURE` is set.
use super::band::band_label;
use super::*;
use crate::theme::tokens::{ThreadRunPhase, phase_hint};
use egui::{Rect, vec2};
use egui_kittest::kittest::NodeT;
use workbench_protocol::events::UiEvent;
use workbench_protocol::namespaces::{ExecutionQuery, LanesEvent, LanesQuery, execution::RunScope};

const TAB: &str = "Subagents tab content";

/// A lane of thr-1 (or of another lead) and the root run it names. The root is never shown by
/// the lead's Agents tab; what is shown is under it.
#[derive(Clone, Copy)]
struct Lane {
    thread: &'static str,
    title: &'static str,
    root: &'static str,
    phase: &'static str,
    waiting_kind: Option<&'static str>,
    closed: bool,
    lead: &'static str,
}

const ALPHA: Lane = Lane {
    thread: "thr-ag-a",
    title: "Lane Alpha",
    root: "lr-a",
    phase: "running",
    waiting_kind: None,
    closed: false,
    lead: "thr-1",
};
/// Waits for its next input: in the list only.
const BETA: Lane = Lane {
    thread: "thr-ag-b",
    title: "Lane Beta",
    root: "lr-b",
    phase: "waiting_for_user",
    waiting_kind: Some("turn_completed"),
    ..ALPHA
};
/// Waits with no reason given, as it does for a subagent it waits for: a pane.
const GAMMA: Lane = Lane {
    thread: "thr-ag-c",
    title: "Lane Gamma",
    root: "lr-c",
    phase: "waiting_for_user",
    waiting_kind: None,
    ..ALPHA
};
/// Runs, but its close stands.
const DELTA: Lane = Lane {
    thread: "thr-ag-d",
    title: "Lane Delta",
    root: "lr-d",
    closed: true,
    ..ALPHA
};
const ECHO: Lane = Lane {
    thread: "thr-ag-e",
    title: "Lane Echo",
    root: "lr-e",
    phase: "done",
    ..ALPHA
};
/// A lane of another lead.
const FOREIGN: Lane = Lane {
    thread: "thr-olane-1",
    title: "Lane Foreign",
    root: "lr-z",
    lead: "thr-7",
    ..ALPHA
};
const LANES: [Lane; 6] = [ALPHA, BETA, GAMMA, DELTA, ECHO, FOREIGN];

/// A run under a lane's root (or under another such run), or the lead's own subagent, as the
/// projection holds it, and the name the scripted core gives it when it is asked.
#[derive(Clone, Copy)]
struct Sub {
    id: &'static str,
    thread: &'static str,
    parent: &'static str,
    name: &'static str,
    phase: &'static str,
}

const fn sub(
    id: &'static str,
    thread: &'static str,
    parent: &'static str,
    name: &'static str,
    phase: &'static str,
) -> Sub {
    Sub {
        id,
        thread,
        parent,
        name,
        phase,
    }
}

/// The lead's own subagent `run-1-a`, and under each lane's root: Alpha's working subagent
/// with a working grandchild and a finished one, Beta's, Gamma's, Delta's (its close stands),
/// Echo's finished one and the other lead's.
const SUBS: [Sub; 9] = [
    sub("run-1-a", "thr-1", "run-1", "agent a", "running"),
    sub("lc-a", "thr-ag-a", "lr-a", "lane worker", "running"),
    sub("lc-ax", "thr-ag-a", "lr-a", "lane worker done", "done"),
    sub("lc-ag", "thr-ag-a", "lc-a", "lane grandchild", "running"),
    sub("lc-b", "thr-ag-b", "lr-b", "beta worker", "running"),
    sub("lc-c", "thr-ag-c", "lr-c", "gamma worker", "running"),
    sub("ld-c", "thr-ag-d", "lr-d", "delta worker", "running"),
    sub("lc-e", "thr-ag-e", "lr-e", "echo worker done", "done"),
    sub("lz-c", "thr-olane-1", "lr-z", "foreign worker", "running"),
];

thread_local! {
    /// The name the scripted core gives each run that is asked for, by run id.
    static RUN_NAMES: std::cell::RefCell<std::collections::BTreeMap<String, String>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
    /// Whether the scripted core leaves the name reads unanswered, until a test answers them.
    static HOLD_NAMES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The name reads the tab asked, in the order asked, with the tag each carries.
    static NAME_READS: std::cell::RefCell<Vec<(u64, workbench_protocol::namespaces::execution::RunRef)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The name reads the scripted core did not answer yet.
    static HELD_READS: std::cell::RefCell<Vec<(u64, workbench_protocol::namespaces::execution::RunRef)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The subagents the scripted core lists for thr-1 in place of its default one, when set.
    static LOCAL_CHILDREN: std::cell::RefCell<Vec<serde_json::Value>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The run listings the scripted core was asked for, as the thread and the scope of each.
    static LIST_DETAILS: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn thread_json(lane: &Lane) -> serde_json::Value {
    json!({"id": lane.thread, "project": "proj-1", "title": lane.title, "state": "idle",
        "lead_thread": lane.lead, "lane": true, "revision": "3",
        "updated_at": "1793800000000"})
}

fn root_json(lane: &Lane) -> serde_json::Value {
    let mut run = json!({"id": lane.root, "thread": lane.thread, "role": "orchestrator",
        "phase": lane.phase, "revision": "4"});
    if let Some(kind) = lane.waiting_kind {
        run["waiting_kind"] = json!(kind);
    }
    run
}

fn lane_json(lane: &Lane) -> serde_json::Value {
    let mut summary = json!({"lane_id": format!("lane-{}", lane.thread),
        "thread_id": lane.thread, "lead_thread_id": lane.lead, "policy": "attached",
        "management_revision": "5", "brief_revision": "2", "objective_preview": "An objective",
        "root_run": lane.root, "generation": "1", "start": "started",
        "last_activity_at": "1", "revision": "1"});
    if lane.closed {
        summary["current_close"] =
            json!({"close_id": format!("close-{}", lane.thread), "kind": "lead_closed"});
    }
    summary
}

fn child(id: &str, thread: &str, parent: &str, name: &str, phase: &str) -> serde_json::Value {
    json!({"summary": {"id": id, "thread": thread, "parent_run": parent, "role": "worker",
            "phase": phase, "revision": "4"},
        "name": name, "lifecycle": "active", "source": "live", "child_count": 0,
        "revision": "4"})
}

/// The children the scripted core lists: thr-1's own subagent, and two of Alpha's root.
fn children_of(thread: &str, parent: &str) -> Vec<serde_json::Value> {
    match (thread, parent) {
        ("thr-1", "run-1") if !LOCAL_CHILDREN.with_borrow(Vec::is_empty) => {
            LOCAL_CHILDREN.with_borrow(Clone::clone)
        }
        ("thr-1", "run-1") => {
            let mut local = child("run-1-a", "thr-1", "run-1", "agent a", "running");
            local["child_count"] = json!(1);
            vec![local]
        }
        ("thr-1", "run-1-a") => vec![child(
            "run-1-aa",
            "thr-1",
            "run-1-a",
            "agent a child",
            "done",
        )],
        ("thr-ag-a", "lr-a") => vec![
            child("lc-a", "thr-ag-a", "lr-a", "lane worker", "running"),
            child("lc-ax", "thr-ag-a", "lr-a", "lane worker done", "done"),
        ],
        _ => Vec::new(),
    }
}

/// The window on thr-1 with `LANES` in the projection and the runs of `SUBS`, and the lead's
/// subagents of `children_of` for the core to list.
fn scope_screen(size: egui::Vec2) -> Screen {
    world_screen(size, &LANES, &SUBS)
}

/// The window on thr-1 with `lanes` and `subs` in the projection, each run named as its `Sub`
/// says when the scripted core is asked.
fn world_screen(size: egui::Vec2, lanes: &[Lane], subs: &[Sub]) -> Screen {
    RUN_NAMES.with_borrow_mut(|names| {
        *names = subs
            .iter()
            .map(|sub| (sub.id.to_owned(), sub.name.to_owned()))
            .collect();
    });
    HOLD_NAMES.set(false);
    NAME_READS.with_borrow_mut(Vec::clear);
    HELD_READS.with_borrow_mut(Vec::clear);
    LIST_DETAILS.with_borrow_mut(Vec::clear);
    LOCAL_CHILDREN.with_borrow_mut(Vec::clear);
    screen_from(
        size,
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            for lane in lanes {
                shared
                    .cache
                    .threads
                    .insert(lane.thread.into(), view(thread_json(lane)));
                shared
                    .cache
                    .runs
                    .insert(lane.root.into(), view(root_json(lane)));
            }
            for sub in subs {
                let run = child(sub.id, sub.thread, sub.parent, "", sub.phase)["summary"].clone();
                shared.cache.runs.insert(sub.id.into(), view(run));
            }
        },
    )
}

/// What `ListLanes` answers for `lead`: the lanes of the world that it manages.
fn listing(world: &[Lane], lead: &str) -> Vec<serde_json::Value> {
    world
        .iter()
        .filter(|lane| lane.lead == lead)
        .map(lane_json)
        .collect()
}

fn lanes_page(items: Vec<serde_json::Value>) -> FeatureReply {
    FeatureReply::Query(Ok(view(
        json!({"type": "lanes", "payload": {"type": "lanes",
        "payload": {"items": items, "snapshot_revision": "1"}}}),
    )))
}

/// What `GetRun` answers: the run, with the name the scripted core gives it, if any.
fn run_reply(target: &workbench_protocol::namespaces::execution::RunRef) -> QueryReply {
    let name = RUN_NAMES.with_borrow(|names| names.get(target.run.as_str()).cloned());
    let sub = SUBS.iter().find(|sub| sub.id == target.run.as_str());
    let detail = json!({"summary": {"id": target.run, "thread": target.thread,
            "parent_run": sub.map(|sub| sub.parent), "role": "worker",
            "phase": sub.map_or("running", |sub| sub.phase), "revision": "4"},
        "name": name.unwrap_or_default(), "lifecycle": "active", "source": "live",
        "child_count": 0, "revision": "4"});
    view(json!({"type": "execution", "payload": {"type": "run", "payload": detail}}))
}

/// What `ListRunDetails` answers: the children of the run the scripted core lists.
fn run_details(q: &workbench_protocol::namespaces::execution::RunDetailsQuery) -> QueryReply {
    LIST_DETAILS
        .with_borrow_mut(|asked| asked.push((q.thread.to_string(), format!("{:?}", q.scope))));
    let items = match &q.scope {
        RunScope::Children { parent } => children_of(q.thread.as_str(), parent.as_str()),
        _ => Vec::new(),
    };
    view(
        json!({"type": "execution", "payload": {"type": "run_details",
        "payload": {"items": items, "snapshot_revision": "1"}}}),
    )
}

impl Screen {
    /// Settles, listing the subagents of `children_of` and answering each `ListLanes` from
    /// `world`, until nothing is asked. Returns the lanes queries asked.
    fn settle_agents(&mut self, world: &[Lane]) -> Vec<LanesQuery> {
        self.settle_agents_sending(world).0
    }

    /// [`Self::settle_agents`], with the other actions the tab sent as well.
    fn settle_agents_sending(&mut self, world: &[Lane]) -> (Vec<LanesQuery>, Vec<Action>) {
        let (mut asked, mut others) = (Vec::new(), Vec::new());
        for _ in 0..12 {
            self.harness.run_steps(2);
            let mut answered = false;
            for action in self.settle() {
                let Action::Feature(FeatureAction {
                    feature: FeatureId::Execution,
                    tag,
                    request: FeatureRequest::Query(Query::Execution(request)),
                }) = action
                else {
                    others.push(action);
                    continue;
                };
                let reply = match request {
                    ExecutionQuery::ListRunDetails(q) => run_details(&q),
                    ExecutionQuery::GetRun(target) => {
                        NAME_READS.with_borrow_mut(|reads| reads.push((tag, target.clone())));
                        if HOLD_NAMES.get() {
                            HELD_READS.with_borrow_mut(|held| held.push((tag, target)));
                            continue;
                        }
                        run_reply(&target)
                    }
                    other => {
                        others.push(Action::Feature(FeatureAction {
                            feature: FeatureId::Execution,
                            tag,
                            request: FeatureRequest::Query(Query::Execution(other)),
                        }));
                        continue;
                    }
                };
                let mut shared = self.shared.lock().unwrap();
                shared
                    .features
                    .reply(FeatureId::Execution, tag, FeatureReply::Query(Ok(reply)));
                answered = true;
            }
            for (tag, query) in HELD_LANE_QUERIES.take() {
                let reply = match &query {
                    Query::Lanes(LanesQuery::ListLanes(list)) => {
                        let items = if list.detached {
                            Vec::new()
                        } else {
                            listing(world, list.lead_thread.as_str())
                        };
                        lanes_page(items)
                    }
                    Query::Lanes(_) => lanes_page(Vec::new()),
                    Query::Execution(ExecutionQuery::ListRunDetails(q)) => {
                        FeatureReply::Query(Ok(run_details(q)))
                    }
                    other => panic!("the lanes feature asked {other:?}"),
                };
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(FeatureId::Lanes, tag, reply);
                if let Query::Lanes(query) = query {
                    asked.push(query);
                }
                answered = true;
            }
            if !answered {
                return (asked, others);
            }
        }
        panic!("the Agents tab kept asking");
    }

    /// Scrolls the list to its end until it stops growing, so that every row of a long list is
    /// drawn: the list shows a screenful more each time its end comes into view.
    fn reveal_rows(&mut self) {
        let (mut rows, mut still) = (usize::MAX, 0);
        while still < 3 {
            let tab = self.rect(TAB);
            self.harness.event(egui::Event::PointerMoved(
                tab.center_top() + vec2(0.0, 120.0),
            ));
            self.harness.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -5000.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            });
            self.harness.run_steps(4);
            let now = self.harness.query_all_by_label_contains("Lane · ").count();
            still = if now == rows { still + 1 } else { 0 };
            rows = now;
        }
    }

    fn count(&self, label: &str) -> usize {
        self.harness.query_all_by_label(label).count()
    }

    /// Whether the list has a row named `title`: the name is a label of the row, and of the
    /// heading of the pane a working run has.
    fn has_row(&self, title: &str) -> bool {
        // A row is one node named by its title and its phase, as in "lane worker done".
        let named = self
            .harness
            .query_all_by_label_contains(title)
            .filter(|node| {
                let node = node.accesskit_node();
                let name = if node.role() == egui::accesskit::Role::Label {
                    node.value()
                } else {
                    node.label()
                }
                .unwrap_or_default();
                name == title || name.starts_with(&format!("{title} "))
            })
            .count();
        named > usize::from(self.has_pane(title))
    }

    fn has_pane(&self, name: &str) -> bool {
        self.count(&format!("Transcript of {name}")) > 0
    }

    fn pick_scope(&mut self, scope: &str) {
        self.harness
            .get_by_label(&format!("Agents scope: {scope}"))
            .click();
        self.harness.run_steps(3);
    }

    /// The marks of a lane thread's run that the panes of the tab carry: what sits in the tab
    /// and is the button named "Open lane: <title>".
    fn lane_marks_in_tab(&self) -> usize {
        let tab = self.rect(TAB);
        self.harness
            .query_all_by_label_contains("Open lane: ")
            .filter(|mark| tab.contains_rect(mark.rect().shrink(0.5)))
            .count()
    }

    fn finished_names(&mut self, count: usize, unread: usize) -> Vec<String> {
        self.harness
            .get_by_label(&band_label(count, unread))
            .click();
        self.harness.run_steps(3);
        SUBS.iter()
            .map(|sub| sub.name)
            .chain(["agent a child"])
            .filter(|name| {
                [true, false].into_iter().any(|unread| {
                    self.harness
                        .query_by_label(&format!(
                            "{name}, {}{}",
                            phase_hint(ThreadRunPhase::Done),
                            if unread { ", unread" } else { "" }
                        ))
                        .is_some()
                })
            })
            .map(str::to_owned)
            .collect()
    }
}

impl Screen {
    /// Opens the lane thread of `lane` from the first list row that names it.
    fn open_lane(&mut self, lane: &str) {
        self.harness
            .query_all_by_label(&format!("Lane · {lane}"))
            .next()
            .unwrap_or_else(|| panic!("a row of {lane}"))
            .click();
        self.harness.run_steps(3);
    }

    /// The ids of the runs the scripted core was asked the name of, in order.
    fn name_reads(&self) -> Vec<String> {
        NAME_READS.with_borrow(|reads| {
            reads
                .iter()
                .map(|(_, target)| target.run.as_str().to_owned())
                .collect()
        })
    }
}

// Given: thr-1 with a subagent of its own and lanes that work, wait for their next input, wait
//        with no reason, are closed, are done, and belong to another lead, each root holding
//        subagents (Alpha's holding a grandchild too)
// When: the Agents tab is drawn with the filter at its default, then on This thread, Lanes,
//       and All again
// Then: All lists the lead's subagent and every subagent under the current roots of thr-1's
//       open lanes, at any depth, by the name the core gave: the working ones are panes marked
//       as a lane's whatever their root waits for, the done ones are in Finished; no root of
//       any lane is a row, a pane or a candidate, and the closed lane's and the other lead's
//       subagents are nowhere; This thread has the lead's subagent alone; Lanes has the lanes'
//       alone
#[test]
fn the_filter_chooses_what_the_list_the_band_and_the_panes_show() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let world = LANES;
    screen.settle_agents(&world);
    screen.harness.get_by_label("Agents scope: All");

    for name in [
        "lane worker",
        "lane grandchild",
        "beta worker",
        "gamma worker",
        "lane worker done",
        "echo worker done",
        "agent a",
    ] {
        assert!(screen.has_row(name), "{name} is a row of All");
    }
    for name in ["delta worker", "foreign worker"] {
        assert!(!screen.has_row(name), "{name} is not a row of All");
        assert!(!screen.has_pane(name), "{name} is not a pane of All");
    }
    for name in [
        "agent a",
        "lane worker",
        "lane grandchild",
        "beta worker",
        "gamma worker",
    ] {
        assert!(screen.has_pane(name), "{name} is a pane of All");
    }
    for name in ["lane worker done", "echo worker done"] {
        assert!(!screen.has_pane(name), "{name} ended: it is Finished");
    }
    for lane in LANES {
        assert_eq!(screen.count(lane.root), 0, "{} is shown nowhere", lane.root);
        assert!(!screen.has_pane(lane.root) && !screen.has_pane(lane.title));
        assert!(!screen.has_row(lane.title));
    }
    assert_eq!(screen.lane_marks_in_tab(), 4, "the lanes' four panes");
    assert_eq!(
        screen.finished_names(2, 2),
        ["lane worker done", "echo worker done"]
    );
    screen.harness.key_press(egui::Key::Escape);

    screen.pick_scope("This thread");
    screen.settle_agents(&world);
    assert!(screen.has_pane("agent a"));
    assert_eq!(screen.lane_marks_in_tab(), 0);
    for sub in SUBS.iter().filter(|sub| sub.thread != "thr-1") {
        assert!(!screen.has_row(sub.name), "{}", sub.name);
        assert!(!screen.has_pane(sub.name), "{}", sub.name);
    }
    assert_eq!(
        screen
            .harness
            .query_all_by_label_contains("Finished:")
            .count(),
        0,
        "no band without a finished subagent"
    );

    screen.pick_scope("Lanes");
    screen.settle_agents(&world);
    assert!(!screen.has_pane("agent a") && !screen.has_row("agent a"));
    assert!(screen.has_row("lane worker") && screen.has_row("beta worker"));
    assert!(screen.has_pane("lane grandchild") && screen.has_pane("gamma worker"));
    assert_eq!(screen.lane_marks_in_tab(), 4);
    screen.harness.get_by_label(&band_label(2, 2));

    screen.pick_scope("All");
    screen.settle_agents(&world);
    assert!(screen.has_pane("agent a") && screen.has_pane("lane worker"));
}

// Given: All, with a row of Alpha's subagent
// When: the lane button of that row is pressed
// Then: Alpha's thread is selected with the Agents tab still shown, listing Alpha's subagents
//       only: the working one is a pane without a lane mark, the finished one is Finished, and
//       no filter is offered; the lead's own subagent and the other lanes' are not shown
#[test]
fn a_lane_thread_shows_its_own_subagents_only() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let world = LANES;
    screen.settle_agents(&world);
    screen.open_lane("Lane Alpha");
    screen.settle_agents(&world);

    assert_eq!(
        screen.harness.state().selected.as_ref().map(|t| t.as_str()),
        Some("thr-ag-a")
    );
    assert!(screen.has_pane("lane worker"), "Alpha's working subagent");
    assert_eq!(screen.lane_marks_in_tab(), 0, "its own run carries no mark");
    assert!(!screen.has_pane("agent a"), "the lead's subagent");
    assert!(!screen.has_row("beta worker"));
    assert_eq!(
        screen.count("Agents scope: All"),
        0,
        "a lane thread offers no filter"
    );
    screen.harness.get_by_label(&band_label(1, 1));
    assert_eq!(screen.finished_names(1, 1), ["lane worker done"]);
    screen.harness.key_press(egui::Key::Escape);
}

// Given: All, with a working subagent of Lane Gamma shown as a pane under a lane mark
// When: the mark is hovered, then pressed
// Then: its tooltip names the lane, and Gamma's thread is selected with its own subagents
//       shown (no mark on its own pane)
#[test]
fn the_lane_mark_of_a_pane_opens_that_lane_thread() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let world = LANES;
    screen.settle_agents(&world);
    assert_eq!(screen.lane_marks_in_tab(), 4);
    let mark = "Open lane: Lane Gamma";

    let cursor = |screen: &Screen| screen.harness.output().platform_output.cursor_icon;
    assert_ne!(cursor(&screen), egui::CursorIcon::PointingHand);

    screen.harness.get_by_label(mark).hover();
    screen.harness.run_steps(4);
    assert_eq!(
        cursor(&screen),
        egui::CursorIcon::PointingHand,
        "the mark shows it can be pressed"
    );
    assert_eq!(
        screen.harness.get_all_by_label(mark).count(),
        2,
        "the button and its tooltip"
    );
    screen.harness.run_steps(20);
    screen.capture("lane-mark-hover");

    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, mark)
        .click();
    screen.harness.run_steps(3);
    screen.settle_agents(&world);
    assert_eq!(
        screen.harness.state().selected.as_ref().map(|t| t.as_str()),
        Some("thr-ag-c")
    );
    assert!(screen.has_pane("gamma worker"));
    assert_eq!(screen.lane_marks_in_tab(), 0, "its own run carries no mark");
}

// Given: the lane thread of Delta, whose close stands, and what the lead lists for it
// When: the lead's thread and Delta's thread are each selected and the tab drawn
// Then: the lead shows nothing of Delta, while Delta's own thread lists its subagents
//       whether or not the lane is closed
#[test]
fn a_closed_lane_hides_its_subagents_from_the_lead_but_not_its_own_thread() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let world = LANES;
    screen.settle_agents(&world);
    assert!(!screen.has_row("delta worker") && !screen.has_pane("delta worker"));
    assert!(!screen.name_reads().contains(&"ld-c".to_owned()));

    screen.harness.state_mut().selected = Some(ThreadId::new("thr-ag-d").unwrap());
    screen.settle_agents(&world);
    assert!(
        screen.has_pane("delta worker"),
        "the closed lane's own subagent is a pane"
    );
}

// Given: Delta closed in the directory, and a new lane the directory has not read, so that the
//        lookup is on its way when the close is lifted
// When: the lookup's answer, which still lists the close, comes after the event of the lift
// Then: the answer does not close it again: Delta's subagent's row and pane stay
#[test]
fn a_late_answer_does_not_close_a_lane_whose_close_was_lifted() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let world = LANES;
    screen.settle_agents(&world);
    assert!(!screen.has_row("delta worker"));

    add_lane(&screen, "thr-ag-f", "Lane Zeta", "lr-f");
    screen.settle();
    let held = HELD_LANE_QUERIES.take();
    let [(tag, _)] = &held[..] else {
        panic!("one lookup is on its way: {}", held.len());
    };
    let stale = {
        let mut world = world.to_vec();
        world.push(zeta());
        listing(&world, "thr-1")
    };
    let mut shared = screen.shared.lock().unwrap();
    shared.features.query_sending(FeatureId::Lanes, *tag);
    drop(shared);

    let lifted = Lane {
        closed: false,
        ..DELTA
    };
    announce(&mut screen, &lifted);
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .reply(FeatureId::Lanes, *tag, lanes_page(stale));
    let world = [ALPHA, BETA, GAMMA, lifted, ECHO, FOREIGN, zeta()];
    screen.settle_agents(&world);
    assert!(
        screen.has_row("delta worker"),
        "the lifted close stays lifted"
    );
    assert!(screen.has_pane("delta worker"));
}

// Given: Alpha shown, and a lookup on its way for a new lane
// When: Alpha's close is announced after the lookup was sent, and the answer, which lists Alpha
//       open, comes last
// Then: Alpha's subagents stay out of the list, the band and the panes
#[test]
fn a_late_answer_does_not_open_a_lane_that_was_closed() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let world = LANES;
    screen.settle_agents(&world);
    assert!(screen.has_row("lane worker") && screen.has_pane("lane worker"));

    add_lane(&screen, "thr-ag-f", "Lane Zeta", "lr-f");
    screen.settle();
    let held = HELD_LANE_QUERIES.take();
    let [(tag, _)] = &held[..] else {
        panic!("one lookup is on its way: {}", held.len());
    };
    let stale = {
        let mut world = world.to_vec();
        world.push(zeta());
        listing(&world, "thr-1")
    };
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .query_sending(FeatureId::Lanes, *tag);

    let closed = Lane {
        closed: true,
        ..ALPHA
    };
    announce(&mut screen, &closed);
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .reply(FeatureId::Lanes, *tag, lanes_page(stale));
    let world = [closed, BETA, GAMMA, DELTA, ECHO, FOREIGN, zeta()];
    screen.settle_agents(&world);
    assert!(
        !screen.has_row("lane worker"),
        "a close that was announced stands"
    );
    assert!(!screen.has_pane("lane worker"));
    assert!(
        screen.has_row("gamma worker"),
        "the other lanes of the answer are taken"
    );
}

fn zeta() -> Lane {
    Lane {
        thread: "thr-ag-f",
        title: "Lane Zeta",
        root: "lr-f",
        ..ALPHA
    }
}

fn add_lane(screen: &Screen, thread: &'static str, title: &'static str, root: &'static str) {
    let lane = Lane {
        thread,
        title,
        root,
        ..ALPHA
    };
    let mut shared = screen.shared.lock().unwrap();
    shared
        .cache
        .threads
        .insert(thread.into(), view(thread_json(&lane)));
    shared
        .cache
        .runs
        .insert(root.into(), view(root_json(&lane)));
}

fn announce(screen: &mut Screen, lane: &Lane) {
    let lane = serde_json::from_value(lane_json(lane)).expect("a lane summary");
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Lanes(LanesEvent::LaneChanged {
            lane,
            also_for: vec![],
        }));
    screen.harness.run_steps(2);
}

// Given: Alpha's root as the lead sees it, with a working subagent under it
// When: the root runs, waits with no reason, waits for its next input, waits for an answer, is
//       done, and its subagent then waits for its next input and ends
// Then: the root is never a row, a pane or a candidate, and the subagent is a pane whatever the
//       root waits for or whether it ended; the subagent's own phase moves it to Finished
#[test]
fn a_subagent_is_placed_by_its_own_phase_whatever_its_root_waits_for() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    screen.settle_agents(&LANES);
    for (phase, kind) in [
        ("running", None),
        ("waiting_for_user", None),
        ("waiting_for_user", Some("turn_completed")),
        ("waiting_for_user", Some("blocking_questions")),
        ("running", None),
        ("done", None),
    ] {
        let alpha = Lane {
            phase,
            waiting_kind: kind,
            ..ALPHA
        };
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .runs
            .insert("lr-a".into(), view(root_json(&alpha)));
        screen.settle_agents(&LANES);
        assert!(
            screen.has_row("lane worker") && screen.has_pane("lane worker"),
            "{phase} {kind:?}"
        );
        assert_eq!(
            screen.count("lr-a"),
            0,
            "{phase} {kind:?}: no root is shown"
        );
        screen.harness.get_by_label(&band_label(2, 2));
    }

    let mut seen = Vec::new();
    for (phase, kind) in [
        ("waiting_for_user", Some("turn_completed")),
        ("waiting_for_user", Some("blocking_questions")),
        ("done", None),
    ] {
        let mut worker = child("lc-a", "thr-ag-a", "lr-a", "", phase)["summary"].clone();
        if let Some(kind) = kind {
            worker["waiting_kind"] = json!(kind);
        }
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .runs
            .insert("lc-a".into(), view(worker));
        screen.settle_agents(&LANES);
        seen.push((
            screen.has_row("lane worker"),
            screen.has_pane("lane worker"),
            screen.count(&band_label(2, 2)) + screen.count(&band_label(3, 3)),
        ));
    }
    // (row, pane, a band of the two or three finished runs)
    assert_eq!(seen, [(true, true, 1), (true, true, 1), (true, false, 1)]);
    screen.harness.get_by_label(&band_label(3, 3));
}

// Given: the default dock in a window of 1024×768 and in one of 960×600, and a lane's subagent
//        whose name is far longer than the pane
// When: the Agents tab is drawn
// Then: the heading of its pane is one row inside the tab: the name, the lane mark, the
//       role, and the menu naming the mode shown share a row; nothing of how the run does is in
//       it
#[test]
fn a_pane_heading_is_one_row_even_with_a_long_title() {
    let long = "Investigate the intermittent redirect failure after the session store migration";
    for size in [vec2(1024.0, 768.0), vec2(960.0, 600.0)] {
        let mut screen = scope_screen(size);
        RUN_NAMES.with_borrow_mut(|names| {
            names.insert("lc-a".to_owned(), long.to_owned());
        });
        screen.settle_agents(&LANES);
        let tab = screen.rect(TAB);
        let menu = screen
            .harness
            .get_by_label_contains(&format!("View of {long}:"))
            .rect();
        assert!(tab.contains_rect(menu.shrink(0.5)), "{size:?}: {menu:?}");
        let row_of = |label: &str| -> Option<Rect> {
            screen
                .harness
                .query_all_by_label(label)
                .map(|node| node.rect())
                .find(|rect| {
                    tab.contains_rect(rect.shrink(0.5))
                        && (rect.center().y - menu.center().y).abs() < 2.0
                })
        };
        for part in [long, "worker"] {
            assert!(
                row_of(part).is_some(),
                "{size:?}: {part} is on the menu's row"
            );
        }
        let mark = row_of("Open lane: Lane Alpha").expect("the lane mark is on the row");
        assert!(tab.contains_rect(mark.shrink(0.5)));
        for how in ["Running", "Waiting", "worker running"] {
            assert!(
                row_of(how).is_none(),
                "{size:?}: how the run is doing is not in the heading"
            );
        }
        if size.x == 960.0 {
            screen.capture("long-title-960x600");
        }
    }
}

// Given: a window as wide as the Finished row and the pane buttons need
// When: the Agents tab is drawn
// Then: a lane subagent's heading keeps the name, the mark, the role and the three buttons on one
//       row, the Browser button enabled: a lane's page is read when it is chosen
#[test]
fn a_wide_pane_heading_is_one_row_with_buttons() {
    let mut screen = scope_screen(vec2(3300.0, 1400.0));
    screen.settle_agents(&LANES);
    let buttons: Vec<Rect> = ["Transcript", "Browser", "Shell"]
        .iter()
        .map(|mode| screen.rect(&format!("Show {mode} of lane worker")))
        .collect();
    assert_eq!(buttons[0].top(), buttons[2].top(), "one row of buttons");
    let y = buttons[0].center().y;
    let on_row = |label: &str| {
        screen
            .harness
            .query_all_by_label(label)
            .any(|node| (node.rect().center().y - y).abs() < 2.0)
    };
    assert!(on_row("lane worker") && on_row("worker") && on_row("Open lane: Lane Alpha"));
    assert!(
        !screen
            .harness
            .get_by_label("Show Browser of lane worker")
            .accesskit_node()
            .is_disabled(),
        "a lane's run offers its page, which is read once it is chosen"
    );
    assert!(
        !screen
            .harness
            .get_by_label("Show Transcript of lane worker")
            .accesskit_node()
            .is_disabled()
    );
}

// Given: the lead with ten lanes more than one page of the directory holds
// When: the tab is drawn on All
// Then: the directory is asked for once per lead and nothing else of the lanes is asked: no
//       lane is read by itself, however many are shown
#[test]
fn the_lanes_are_read_by_the_leads_one_listing_only() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let asked = screen.settle_agents(&LANES);
    assert!(
        asked
            .iter()
            .all(|query| matches!(query, LanesQuery::ListLanes(list) if !list.detached)),
        "{asked:?}"
    );
    assert!(
        asked
            .iter()
            .filter(|query| matches!(query,
            LanesQuery::ListLanes(list) if list.lead_thread.as_str() == "thr-1"))
            .count()
            <= 2,
        "{asked:?}"
    );
}

// Given: All, with panes of the lanes' working subagents (a grandchild among them) stacked
//        beside the lead's own subagent, and finished ones of lanes in the band
// When: the tab is drawn
// Then: each pane reads the history of its own run from the thread that owns it, the lane's
//       from the lane thread and the lead's from thr-1; a finished candidate that is not open,
//       a root, a closed lane's and another lead's subagent are read from none
#[test]
fn each_pane_reads_its_run_from_the_thread_that_owns_it() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    let (_, sent) = screen.settle_agents_sending(&LANES);
    let mut asked: Vec<(String, String)> = sent
        .iter()
        .filter_map(|action| match action {
            Action::History(thread, Some((run, _)), _) => {
                Some((thread.as_str().to_owned(), run.as_str().to_owned()))
            }
            _ => None,
        })
        .collect();
    asked.sort();
    assert_eq!(
        asked,
        [
            ("thr-1".to_owned(), "run-1-a".to_owned()),
            ("thr-ag-a".to_owned(), "lc-a".to_owned()),
            ("thr-ag-a".to_owned(), "lc-ag".to_owned()),
            ("thr-ag-b".to_owned(), "lc-b".to_owned()),
            ("thr-ag-c".to_owned(), "lc-c".to_owned()),
        ]
    );
}

// Given: Alpha's subagents shown under its root `lr-a`
// When: a parentless run that is not the root its directory entry names appears in Alpha's
//       thread, with a subagent of its own and no event of the lane, and the tab is drawn on
// Then: the lead's lanes are read again once, and the subagents of the entry's new root replace
//       those of the old one in every part, whatever the old root's run state; the old root's
//       subagents the projection still holds are shown nowhere
#[test]
fn a_root_change_without_an_event_reads_the_lanes_again_once() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    screen.settle_agents(&LANES);
    let successor = Lane {
        root: "lr-a2",
        phase: "waiting_for_approval",
        ..ALPHA
    };
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("lr-a2".into(), view(root_json(&successor)));
    RUN_NAMES.with_borrow_mut(|names| {
        names.insert("lc-a2".to_owned(), "successor worker".to_owned());
    });
    let worker = child("lc-a2", "thr-ag-a", "lr-a2", "", "running")["summary"].clone();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("lc-a2".into(), view(worker));
    let world = [successor, BETA, GAMMA, DELTA, ECHO, FOREIGN];
    let asked = screen.settle_agents(&world);
    let reread = asked
        .iter()
        .filter(|query| {
            matches!(query, LanesQuery::ListLanes(list)
                if list.lead_thread.as_str() == "thr-1" && !list.detached)
        })
        .count();
    assert_eq!(reread, 1, "{asked:?}");
    assert!(screen.has_pane("successor worker"));
    for old in ["lane worker", "lane grandchild"] {
        assert!(
            !screen.has_row(old) && !screen.has_pane(old),
            "{old} hangs from the old root"
        );
    }
    assert!(!screen.has_row("lane worker done"));
    let again = screen.settle_agents(&world);
    assert!(
        again.is_empty(),
        "the old root remaining asks no more: {again:?}"
    );
}

// Given: the default dock at 1024×768 with the lanes of the first test
// When: the filter is on All, This thread and Lanes, and then Alpha's thread is opened
// Then: each state is a frame of the window, saved for the person who reads it when
//       `EVORCH_CORE_CLIENT_CAPTURE` is set; the lane subagents' panes and the lead's own
//       show the headings the tab promises in the first two, and the lane thread shows no mark
#[test]
fn the_filter_states_are_saved_at_the_default_dock_size() {
    let mut screen = scope_screen(vec2(1024.0, 768.0));
    screen.settle_agents(&LANES);
    assert!(screen.has_row("lane worker done") && !screen.has_pane("lane worker done"));
    assert!(screen.has_pane("lane worker"));
    screen.capture("all-1024x768");

    screen.pick_scope("This thread");
    screen.settle_agents(&LANES);
    assert!(screen.has_pane("agent a"));
    assert_eq!(screen.lane_marks_in_tab(), 0);
    screen.capture("this-thread-1024x768");

    screen.pick_scope("Lanes");
    screen.settle_agents(&LANES);
    assert!(screen.has_row("gamma worker"));
    screen.capture("lanes-1024x768");

    screen.open_lane("Lane Alpha");
    screen.settle_agents(&LANES);
    assert_eq!(screen.lane_marks_in_tab(), 0);
    screen.capture("lane-thread-1024x768");
}

// Given: a window tall enough for every pane of the lanes of the first test
// When: the filter is on All, then Lanes
// Then: the frames saved show the lanes' working subagents as panes beside the lead's own,
//       and their finished ones as rows only
#[test]
fn the_panes_of_every_lane_are_saved_in_a_tall_window() {
    let mut screen = scope_screen(vec2(1440.0, 1900.0));
    screen.settle_agents(&LANES);
    for title in ["lane worker", "gamma worker", "agent a"] {
        assert!(screen.has_pane(title), "{title}");
    }
    assert!(screen.has_row("echo worker done") && !screen.has_pane("echo worker done"));
    screen.capture("all-1440x1900");

    screen.pick_scope("Lanes");
    screen.settle_agents(&LANES);
    assert!(screen.has_pane("gamma worker") && !screen.has_pane("agent a"));
    screen.capture("lanes-1440x1900");
}

// Given: All, with the lead's own subagent holding a subagent of its own, and lanes
// When: This thread is chosen, the subagent's Subagents (1) is pressed (the list goes one level
//       down), and then All is chosen without going back up
// Then: the list stays one level down and shows the lanes' subagents again, and the band
//       and the panes show them as they did on All
#[test]
fn the_lanes_are_listed_on_all_while_the_local_list_is_drilled_into() {
    let mut screen = scope_screen(vec2(1440.0, 2400.0));
    screen.settle_agents(&LANES);
    screen.pick_scope("This thread");
    screen.settle_agents(&LANES);
    screen.harness.get_by_label("Subagents (1)").click();
    screen.settle_agents(&LANES);
    assert!(screen.count("agent a child") > 0, "the list went down");
    assert!(!screen.has_row("lane worker"));

    screen.pick_scope("All");
    screen.settle_agents(&LANES);
    screen.reveal_rows();
    assert!(screen.count("agent a child") > 0, "the list stays down");
    for name in [
        "lane worker",
        "lane grandchild",
        "beta worker",
        "gamma worker",
        "echo worker done",
    ] {
        assert!(screen.has_row(name), "{name} is a row while drilled");
    }
    assert!(!screen.has_row("delta worker") && !screen.has_row("foreign worker"));
    assert!(screen.has_pane("lane worker") && screen.has_pane("gamma worker"));
    assert!(!screen.has_pane("echo worker done"));
    screen.harness.get_by_label(&band_label(2, 2));
}

/// What the scripted core says of the page of Alpha's subagent, which belongs to the lane thread.
#[derive(Clone, Copy)]
enum LanePageIs {
    Listed,
    None,
    Refused,
}

mod lane_browser {
    use super::*;
    use workbench_protocol::{
        commands::{Command, CommandReply, CommandResult},
        ids::{ProjectId, RunId, ThreadId},
        namespaces::browser::{
            BrowserCommand, BrowserQuery, BrowserReply, BrowserResult,
            observation::{
                ObservationId, ObservationReply, ObservationResult, ObservationScope,
                ObservationState,
            },
        },
    };

    fn oid(n: u64) -> ObservationId {
        ObservationId::new(format!("{n:032x}")).unwrap()
    }

    fn lane_scope() -> ObservationScope {
        ObservationScope {
            project: ProjectId::new("proj-1").unwrap(),
            thread: ThreadId::new(ALPHA.thread).unwrap(),
            run: RunId::new("lc-a").unwrap(),
            incarnation: RunId::new("inc-1").unwrap(),
            core_epoch: 7,
            browser_generation: 1,
            page_generation: 1,
        }
    }

    fn observation(reply: ObservationReply) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
            reply,
        ))))
    }

    fn answer(request: &FeatureRequest, page: LanePageIs) -> FeatureReply {
        match request {
            FeatureRequest::Query(Query::Browser(BrowserQuery::ListAgentRuns {
                thread, ..
            })) => match (thread.as_str() == ALPHA.thread, page) {
                (true, LanePageIs::Refused) => {
                    FeatureReply::Query(Err(FeatureError::new("the core could not list pages")))
                }
                (true, LanePageIs::Listed) => observation(ObservationReply::Runs {
                    scopes: vec![lane_scope()],
                }),
                _ => observation(ObservationReply::Runs { scopes: Vec::new() }),
            },
            FeatureRequest::Command(Command::Browser(BrowserCommand::SubscribeAgentFrames {
                ..
            })) => FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Browser(
                BrowserResult::AgentObservation(ObservationResult::Subscribed {
                    subscription: oid(100),
                    state: ObservationState::Starting,
                }),
            )))),
            FeatureRequest::Query(Query::Browser(BrowserQuery::GetAgentSubscription {
                subscription,
            })) => observation(ObservationReply::Subscription {
                subscription: subscription.clone(),
                scope: lane_scope(),
                token: Some(oid(200)),
                state: ObservationState::Starting,
            }),
            FeatureRequest::Query(Query::Browser(BrowserQuery::GetAgentObservation { scope })) => {
                observation(ObservationReply::Snapshot(Box::new(
                    workbench_protocol::namespaces::browser::observation::ObservationSnapshot {
                        scope: scope.clone(),
                        revision: 1,
                        state: ObservationState::Live,
                        tabs: Vec::new(),
                        active_tab: None,
                        activity: Vec::new(),
                    },
                )))
            }
            other => panic!("the browser feature asked {other:?}"),
        }
    }

    impl Screen {
        /// Settles the Agents tab and answers what the browser feature asks, until nothing is
        /// asked. Returns what it asked.
        pub(super) fn serve_lane_browser(&mut self, page: LanePageIs) -> Vec<FeatureRequest> {
            let mut asked = Vec::new();
            for _ in 0..12 {
                let (_, others) = self.settle_agents_sending(&LANES);
                let mut answered = false;
                for action in others {
                    let Action::Feature(FeatureAction {
                        feature: FeatureId::Browser,
                        tag,
                        request,
                    }) = action
                    else {
                        continue;
                    };
                    let reply = answer(&request, page);
                    asked.push(request);
                    self.shared
                        .lock()
                        .unwrap()
                        .features
                        .reply(FeatureId::Browser, tag, reply);
                    answered = true;
                }
                if !answered {
                    return asked;
                }
            }
            panic!("the browser feature kept asking");
        }

        /// Chooses the Browser of lane worker's pane, through its menu when the pane is narrow.
        pub(super) fn choose_lane_browser(&mut self) {
            let button = "Show Browser of lane worker";
            if self.harness.query_by_label(button).is_none() {
                self.harness
                    .get_by_label_contains("View of lane worker:")
                    .click();
                self.harness.run_steps(3);
            }
            self.harness.get_by_label(button).click();
            self.harness.run_steps(3);
        }
    }

    pub(super) fn browser_asked_lists(asked: &[FeatureRequest], thread: &str) -> usize {
        asked
            .iter()
            .filter(|request| {
                matches!(request, FeatureRequest::Query(Query::Browser(
                    BrowserQuery::ListAgentRuns { thread: t, .. })) if t.as_str() == thread)
            })
            .count()
    }

    pub(super) fn subscribed_runs(asked: &[FeatureRequest]) -> Vec<String> {
        asked
            .iter()
            .filter_map(|request| match request {
                FeatureRequest::Command(Command::Browser(
                    BrowserCommand::SubscribeAgentFrames { scope },
                )) => Some(scope.run.to_string()),
                _ => None,
            })
            .collect()
    }
}

use lane_browser::{browser_asked_lists, subscribed_runs};

// Given: Alpha's pane (a lane's run, so of another thread than the one the tab is on), whose
//        thread lists no page for it
// When: its Browser is chosen
// Then: Alpha's thread is asked once and the lead's selection stays; the pane says there is
//       no page and offers the way back, which restores the transcript; no other lane is read
#[test]
fn a_lane_run_with_no_page_says_so_and_goes_back_to_its_transcript() {
    let mut screen = scope_screen(vec2(1440.0, 1300.0));
    screen.settle_agents(&LANES);
    screen.serve_lane_browser(LanePageIs::None);
    screen.choose_lane_browser();
    let asked = screen.serve_lane_browser(LanePageIs::None);
    assert_eq!(browser_asked_lists(&asked, ALPHA.thread), 1, "{asked:?}");
    assert_eq!(
        browser_asked_lists(&asked, GAMMA.thread) + browser_asked_lists(&asked, BETA.thread),
        0,
        "no other lane is read: {asked:?}"
    );
    assert!(subscribed_runs(&asked).is_empty());
    screen
        .harness
        .get_by_label_contains("This run has no browser page open.");
    assert_eq!(
        screen.harness.state().selected.as_ref().map(|t| t.as_str()),
        Some("thr-1"),
        "the lead's selection stays"
    );
    screen.capture("lane-browser-no-page");

    screen
        .harness
        .get_by_label("Back to the transcript of lane worker")
        .click();
    let later = screen.serve_lane_browser(LanePageIs::None);
    assert!(later.is_empty(), "{later:?}");
    assert!(screen.has_pane("lane worker"), "the transcript is back");
    assert_eq!(screen.count("This run has no browser page open."), 0);
}

// Given: Alpha's pane whose thread's list is refused
// When: its Browser is chosen, and then the core lists the page and Retry is pressed
// Then: the refusal is told as a failure, apart from "no page", with Retry and the way back; Retry
//       reads the thread again and watches the page, one subscription, the lead's selection kept
#[test]
fn a_failed_read_of_a_lane_page_says_why_and_can_be_retried() {
    let mut screen = scope_screen(vec2(1440.0, 1300.0));
    screen.settle_agents(&LANES);
    screen.serve_lane_browser(LanePageIs::Refused);
    screen.choose_lane_browser();
    let asked = screen.serve_lane_browser(LanePageIs::Refused);
    assert_eq!(browser_asked_lists(&asked, ALPHA.thread), 1, "{asked:?}");
    screen
        .harness
        .get_by_label_contains("the core could not list pages");
    assert_eq!(screen.count("This run has no browser page open."), 0);
    screen
        .harness
        .get_by_label("Back to the transcript of lane worker");
    screen.capture("lane-browser-failed");

    screen
        .harness
        .get_by_label("Retry the browser page of lane worker")
        .click();
    let asked = screen.serve_lane_browser(LanePageIs::Listed);
    assert_eq!(browser_asked_lists(&asked, ALPHA.thread), 1, "{asked:?}");
    assert_eq!(subscribed_runs(&asked), ["lc-a"], "{asked:?}");
    assert_eq!(
        screen.harness.state().selected.as_ref().map(|t| t.as_str()),
        Some("thr-1")
    );
    assert_eq!(screen.count("the core could not list pages"), 0);
}

mod descendants;
mod order;
