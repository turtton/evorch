//! The sidebar's reads of the learning of Idle and Done rows, observed as the requests the
//! features queue for the client while the whole window draws: which rows ask, how often, how
//! many wait at once, that the selected thread's own reads never wait behind them, and what
//! the answers put on the rows.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::{
    commands::ThreadTarget,
    events::UiEvent,
    namespaces::{
        ExecutionEvent, ExecutionQuery, ExecutionReply,
        execution::{LearningStage, LearningStageView, ThreadExecution},
    },
};

use super::*;
use crate::core_client::features::workspace::learning::LEARNING_READS_IN_FLIGHT;

/// Done threads "Bulk 00" to "Bulk 63": more rows than the sidebar shows at once.
const DONE: usize = 64;

/// Threads that are not Done and must never be asked for: running, waiting for the user and
/// failed.
const NOT_DONE: [(&str, &str); 3] = [
    ("thr-pool-1", "running"),
    ("thr-pool-2", "waiting_for_user"),
    ("thr-pool-3", "failed"),
];

/// How tall one row of the sidebar is at most, with its padding: the slack that a row only
/// partly in sight needs when its title is measured against the sidebar.
const ROW: f32 = 32.0;

thread_local! {
    /// The root run the core names for a thread whose root was replaced.
    static ROOTS: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
}

/// The room above the first row: the tab bar, the toolbar and the project row.
const HEADER: f32 = 96.0;

fn done_thread(n: usize) -> String {
    format!("thr-bulk-{n:02}")
}

fn done_title(n: usize) -> String {
    format!("Bulk {n:02}")
}

fn root_of(thread: &str) -> String {
    format!("run-bulk-{}", thread.strip_prefix("thr-bulk-").unwrap())
}

fn add_thread(shared: &mut Shared, id: &str, title: &str, updated: u64) {
    let thread: ThreadSummary = view(json!({
        "id": id, "project": "proj-1", "title": title, "state": "idle",
        "revision": "3", "updated_at": updated.to_string(),
    }));
    shared.cache.threads.insert(id.into(), thread);
}

fn add_run(shared: &mut Shared, id: &str, thread: &str, phase: &str) {
    let run: RunSummary = view(json!({
        "id": id, "thread": thread, "role": "orchestrator", "phase": phase, "revision": "4",
    }));
    shared.cache.runs.insert(id.into(), run);
}

/// A window whose first project holds `DONE` Done threads and the `NOT_DONE` ones besides the
/// fixture's own.
fn learning_screen() -> Screen {
    ROOTS.with_borrow_mut(BTreeMap::clear);
    screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            for n in 0..DONE {
                let id = done_thread(n);
                add_thread(shared, &id, &done_title(n), 1_793_000_000_000 + n as u64);
                add_run(shared, &root_of(&id), &id, "done");
            }
            for (index, (id, phase)) in NOT_DONE.into_iter().enumerate() {
                let title = format!("Pool {}", index + 1);
                add_thread(shared, id, &title, 1_793_000_000_000 + 10 * index as u64);
                add_run(shared, &format!("run-{id}"), id, phase);
            }
        },
    )
}

/// What the features asked for, in the order they asked.
#[derive(Default)]
struct Seen {
    /// The sidebar's learning reads: tag and thread.
    learning: Vec<(u64, String)>,
    answered: BTreeSet<u64>,
    /// The selected thread's own execution reads, by the execution feature.
    executions: Vec<(u64, String)>,
    executions_answered: BTreeSet<u64>,
    details: Vec<String>,
}

impl Seen {
    fn in_flight(&self) -> usize {
        self.learning
            .iter()
            .filter(|(tag, _)| !self.answered.contains(tag))
            .count()
    }

    fn asked(&self) -> Vec<&str> {
        self.learning
            .iter()
            .map(|(_, thread)| thread.as_str())
            .collect()
    }

    fn asked_set(&self) -> BTreeSet<String> {
        self.learning
            .iter()
            .map(|(_, thread)| thread.clone())
            .collect()
    }
}

fn execution_of(thread: &str, learning: Vec<LearningStageView>) -> ExecutionReply {
    ExecutionReply::ThreadExecution(Box::new(ThreadExecution {
        thread: ThreadId::new(thread).unwrap(),
        root_run: None,
        goal: None,
        ledger: None,
        learning,
    }))
}

/// What the core would say of a Done thread: every fifth one's learning failed.
fn learning_of(thread: &str) -> ExecutionReply {
    let n: usize = thread.strip_prefix("thr-bulk-").unwrap().parse().unwrap();
    let stage = if n.is_multiple_of(5) {
        LearningStage::Failed
    } else {
        LearningStage::Done
    };
    execution_of(
        thread,
        vec![LearningStageView {
            source_run: RunId::new(root_of(thread)).unwrap(),
            stage,
        }],
    )
}

impl Screen {
    /// Draws and answers the workspace reads until quiet, and notes the other requests.
    fn pump_learning(&mut self, seen: &mut Seen) {
        let details = RefCell::new(Vec::new());
        let others = self.settle_with(&|query, reply| {
            if let WorkspaceQuery::GetThreadDetail(target) = query {
                details.borrow_mut().push(target.thread.as_str().to_owned());
            }
            // The core's detail names the root run of the thread, which the fixture's own
            // threads do not.
            if let WorkspaceReply::ThreadDetail(detail) = reply
                && detail.thread.as_str().starts_with("thr-bulk-")
            {
                let root = ROOTS.with_borrow(|roots| roots.get(detail.thread.as_str()).cloned());
                let root = root.unwrap_or_else(|| root_of(detail.thread.as_str()));
                detail.root_run = Some(RunId::new(root).unwrap());
            }
        });
        seen.details.extend(details.into_inner());
        for action in others {
            let Action::Feature(FeatureAction {
                feature,
                tag,
                request:
                    FeatureRequest::Query(Query::Execution(ExecutionQuery::GetThreadExecution(
                        ThreadTarget { thread },
                    ))),
            }) = action
            else {
                continue;
            };
            match feature {
                FeatureId::Workspace => seen.learning.push((tag, thread.as_str().to_owned())),
                FeatureId::Execution => seen.executions.push((tag, thread.as_str().to_owned())),
                other => panic!("{other:?} asked for a thread execution"),
            }
        }
    }

    /// Answers every learning read not answered yet with what `answer` makes of its thread.
    fn answer_learning(&mut self, seen: &mut Seen, answer: impl Fn(&str) -> ExecutionReply) {
        let due: Vec<(u64, String)> = seen
            .learning
            .iter()
            .filter(|(tag, _)| !seen.answered.contains(tag))
            .cloned()
            .collect();
        for (tag, thread) in due {
            let reply = FeatureReply::Query(Ok(QueryReply::Execution(answer(&thread))));
            self.shared
                .lock()
                .unwrap()
                .features
                .reply(FeatureId::Workspace, tag, reply);
            seen.answered.insert(tag);
        }
    }

    /// Draws and answers every learning read as it comes until none is asked.
    fn pump_answering_learning(&mut self, seen: &mut Seen) {
        loop {
            let before = seen.learning.len();
            self.pump_learning(seen);
            self.answer_learning(seen, learning_of_or_empty);
            if seen.learning.len() == before {
                return;
            }
        }
    }

    fn sidebar_rect(&self) -> egui::Rect {
        let dock = &self.harness.state().dock;
        let path = dock.find_tab(&CoreTab::Projects).expect("the Projects tab");
        dock.leaf(path.node_path()).expect("a leaf").rect
    }

    /// Shows every family of the project, as "See more" pressed until it is gone leaves the
    /// sidebar: the limit it raises is the egui memory the button writes.
    fn show_every_family(&mut self) {
        let limit = crate::panes::sidebar_widgets::family_limit_id("proj-1");
        self.harness
            .ctx
            .data_mut(|data| data.insert_temp(limit, 1000usize));
    }

    /// Scrolls the sidebar by `dy` points downwards (upwards when negative).
    fn scroll_sidebar(&mut self, dy: f32) {
        let center = self.sidebar_rect().center();
        self.harness.event(egui::Event::PointerMoved(center));
        self.harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        self.harness.run_steps(2);
    }

    /// The Done rows whose title lies (by `slack` points, negative to be inside) in the sidebar.
    fn done_rows_within(&self, slack: f32) -> BTreeSet<String> {
        let sidebar = self.sidebar_rect();
        let window = egui::Rect::from_min_max(
            egui::pos2(sidebar.left(), sidebar.top() + HEADER - slack),
            egui::pos2(sidebar.right(), sidebar.bottom() + slack),
        );
        (0..DONE)
            .filter(|&n| {
                self.harness
                    .query_by_label(&done_title(n))
                    .is_some_and(|node| {
                        let rect = node.rect();
                        rect.top() >= window.top() && rect.bottom() <= window.bottom()
                    })
            })
            .map(done_thread)
            .collect()
    }

    /// The Done rows whose title lies wholly outside the sidebar, below it.
    fn done_rows_below(&self) -> BTreeSet<String> {
        let sidebar = self.sidebar_rect();
        (0..DONE)
            .filter(|&n| {
                self.harness
                    .query_by_label(&done_title(n))
                    .is_some_and(|node| node.rect().top() > sidebar.bottom() + ROW)
            })
            .map(done_thread)
            .collect()
    }
}

fn learning_of_or_empty(thread: &str) -> ExecutionReply {
    learning_of(thread)
}

fn changed(thread: &str) -> UiEvent {
    UiEvent::Execution(ExecutionEvent::ThreadExecutionChanged {
        thread: ThreadId::new(thread).unwrap(),
        goal: None,
    })
}

// Given: a project with 64 Done threads (more than a screen), three threads that are not Done,
//        and the sidebar showing them all
// When: the sidebar is at its top, and then scrolled through to its end, every read answered
// Then: C-1a: only Done rows in sight asked, each Done thread exactly once, and no Done row
//       out of sight asked before it was scrolled to, nor any row that is not Done;
//       C-1e: at least thirty different Done rows were drawn in sight and asked
#[test]
fn only_the_done_rows_in_sight_ask_for_their_learning_once_each() {
    let mut screen = learning_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.scroll_sidebar(-1.0e6);
    screen.pump_answering_learning(&mut seen);

    let below = screen.done_rows_below();
    assert!(
        below.len() >= 20,
        "the fixture has Done rows below the sidebar: {}",
        below.len()
    );
    let asked = seen.asked_set();
    assert!(
        asked.is_disjoint(&below),
        "rows below the sidebar asked: {:?}",
        asked.intersection(&below).collect::<Vec<_>>()
    );
    let outside = screen.done_rows_within(ROW);
    assert!(!outside.is_empty());
    assert!(
        asked.is_subset(&outside),
        "asked: {asked:?}, in sight: {outside:?}"
    );

    let mut drawn: BTreeSet<String> = screen.done_rows_within(-ROW);
    for _ in 0..80 {
        screen.scroll_sidebar(120.0);
        screen.pump_answering_learning(&mut seen);
        let near = screen.done_rows_within(ROW);
        let asked = seen.asked_set();
        let before_scroll: BTreeSet<_> = drawn.union(&near).cloned().collect();
        assert!(
            asked.is_subset(&before_scroll),
            "a row asked before it was in sight: {:?}",
            asked.difference(&before_scroll).collect::<Vec<_>>()
        );
        drawn.extend(screen.done_rows_within(-ROW));
    }
    assert!(drawn.len() >= 30, "drawn in sight: {}", drawn.len());
    assert_eq!(
        seen.asked_set(),
        (0..DONE).map(done_thread).collect(),
        "every Done thread was in sight and asked"
    );
    let mut asks = seen.asked();
    asks.sort_unstable();
    asks.dedup();
    assert_eq!(asks.len(), seen.learning.len(), "no thread asked twice");
    assert!(
        seen.asked_set()
            .iter()
            .all(|thread| thread.starts_with("thr-bulk-")),
        "a row that is not Done asked: {:?}",
        seen.asked_set()
    );
}

// Given: more Done rows in sight than the bound allows in flight, whose reads are held
// When: frames are drawn for as long as it takes, and then the reads are answered one by one
// Then: C-1c: never more than LEARNING_READS_IN_FLIGHT wait, whatever the frames, and every
//       row in sight is asked once in the end
#[test]
fn no_more_learning_reads_wait_than_the_bound_allows() {
    let mut screen = learning_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.pump_learning(&mut seen);
    for _ in 0..20 {
        screen.harness.run_steps(2);
        screen.pump_learning(&mut seen);
    }
    assert_eq!(
        seen.in_flight(),
        LEARNING_READS_IN_FLIGHT,
        "the bound is reached and held: {:?}",
        seen.asked()
    );
    assert!(seen.in_flight() <= LEARNING_READS_IN_FLIGHT);

    let mut peak = 0;
    for _ in 0..(DONE * 2) {
        let held: Vec<(u64, String)> = seen
            .learning
            .iter()
            .filter(|(tag, _)| !seen.answered.contains(tag))
            .cloned()
            .collect();
        let Some((tag, thread)) = held.into_iter().next() else {
            break;
        };
        let reply = FeatureReply::Query(Ok(QueryReply::Execution(learning_of(&thread))));
        screen
            .shared
            .lock()
            .unwrap()
            .features
            .reply(FeatureId::Workspace, tag, reply);
        seen.answered.insert(tag);
        screen.pump_learning(&mut seen);
        peak = peak.max(seen.in_flight());
        assert!(seen.in_flight() <= LEARNING_READS_IN_FLIGHT);
    }
    assert!(peak <= LEARNING_READS_IN_FLIGHT);
    let in_sight = screen.done_rows_within(-ROW);
    assert!(in_sight.is_subset(&seen.asked_set()));
    let mut asks = seen.asked();
    asks.sort_unstable();
    asks.dedup();
    assert_eq!(asks.len(), seen.learning.len(), "no thread asked twice");
}

// Given: the learning reads of every Done row in sight asked and answered
// When: frames are drawn with nothing new; then the core says the execution of one row's
//       thread changed (and of a thread that is not a row, and of one that is not Done); then a
//       new root run appears for one row; then a read is refused; then a new session replaces
//       the projection
// Then: C-1b: nothing is asked by drawing again or by a refusal; each change asks once, for
//       that thread only; the new root asks once; the new session asks once for each row in
//       sight
#[test]
fn a_row_is_asked_again_only_by_its_change_its_new_root_or_a_new_session() {
    let mut screen = learning_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.pump_answering_learning(&mut seen);
    let rows = screen.done_rows_within(-ROW);
    // With egui 0.38 the rows sit a pixel or so lower in the sidebar, which leaves one row less in sight.
    assert!(rows.len() >= 4, "rows in sight: {}", rows.len());
    let asked_before = seen.learning.len();
    for _ in 0..10 {
        screen.harness.run_steps(2);
        screen.pump_answering_learning(&mut seen);
    }
    assert_eq!(
        seen.learning.len(),
        asked_before,
        "drawing again asks nothing"
    );

    let row = rows.iter().next().unwrap().clone();
    let other = rows.iter().nth(1).unwrap().clone();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.features.event(&changed("thr-not-a-row"));
        shared.features.event(&changed("thr-pool-1"));
    }
    screen.pump_answering_learning(&mut seen);
    assert_eq!(
        seen.learning.len(),
        asked_before,
        "other threads' changes ask nothing"
    );

    screen.shared.lock().unwrap().features.event(&changed(&row));
    screen.shared.lock().unwrap().features.event(&changed(&row));
    screen.pump_answering_learning(&mut seen);
    assert_eq!(seen.learning.len(), asked_before + 1);
    assert_eq!(seen.learning.last().unwrap().1, row);
    for _ in 0..5 {
        screen.harness.run_steps(2);
        screen.pump_answering_learning(&mut seen);
    }
    assert_eq!(seen.learning.len(), asked_before + 1);

    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.runs.remove(&root_of(&other));
        add_run(&mut shared, "run-bulk-new-root", &other, "done");
        ROOTS.with_borrow_mut(|roots| roots.insert(other.clone(), "run-bulk-new-root".into()));
        // The core tells clients to read the sidebar again, the details with it.
        shared.features.event(&UiEvent::Workspace(
            workbench_protocol::namespaces::WorkspaceEvent::WorkspaceChanged {
                revision: workbench_protocol::wire::Revision(9),
            },
        ));
    }
    screen.pump_answering_learning(&mut seen);
    assert_eq!(
        seen.learning.len(),
        asked_before + 2,
        "the new root asks once"
    );
    assert_eq!(seen.learning.last().unwrap().1, other);

    screen.shared.lock().unwrap().features.event(&changed(&row));
    screen.pump_learning(&mut seen);
    let (tag, refused) = seen.learning.last().cloned().unwrap();
    assert_eq!(refused, row);
    let refusal = FeatureReply::Query(Err(FeatureError::new("refused")));
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .reply(FeatureId::Workspace, tag, refusal);
    seen.answered.insert(tag);
    let count = seen.learning.len();
    for _ in 0..10 {
        screen.harness.run_steps(2);
        screen.pump_answering_learning(&mut seen);
    }
    assert_eq!(
        seen.learning.len(),
        count,
        "a refusal is not asked again by drawing"
    );

    screen
        .shared
        .lock()
        .unwrap()
        .features
        .begin_session(&[], Vec::new());
    let count = seen.learning.len();
    screen.pump_answering_learning(&mut seen);
    let reasked: Vec<&str> = seen.learning[count..]
        .iter()
        .map(|(_, thread)| thread.as_str())
        .collect();
    let mut unique = reasked.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        reasked.len(),
        "once for each row: {reasked:?}"
    );
    assert!(
        screen
            .done_rows_within(-ROW)
            .iter()
            .all(|thread| unique.contains(&thread.as_str())),
        "every row in sight asked again"
    );
    let count = seen.learning.len();
    for _ in 0..5 {
        screen.harness.run_steps(2);
        screen.pump_answering_learning(&mut seen);
    }
    assert_eq!(seen.learning.len(), count);
}

// Given: the learning reads in flight at their bound, held unanswered
// When: a thread the sidebar knows no detail of is selected, behind twenty other threads
//       whose details are still to be read
// Then: C-1d: its detail and its execution (the execution feature's own read) are both sent
//       while the learning reads still wait, and they are not counted among those
#[test]
fn selecting_a_thread_is_not_held_back_by_the_learning_reads_in_flight() {
    let mut screen = learning_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.pump_learning(&mut seen);
    assert_eq!(seen.in_flight(), LEARNING_READS_IN_FLIGHT);
    let learning_before = seen.learning.len();
    let executions_before = seen.executions.len();

    let late: Vec<String> = (0..21).map(|n| format!("thr-pool-{}", 40 + n)).collect();
    {
        let mut shared = screen.shared.lock().unwrap();
        for (n, id) in late.iter().enumerate() {
            add_thread(
                &mut shared,
                id,
                &format!("Pool {}", 40 + n),
                1_793_100_000_000,
            );
        }
    }
    let target = late.last().unwrap().clone();
    {
        let state = screen.harness.state_mut();
        state.selected = Some(ThreadId::new(&target).unwrap());
    }
    screen.pump_learning(&mut seen);

    assert!(
        seen.details.contains(&target),
        "the selected thread's detail: {:?}",
        seen.details
    );
    assert!(
        seen.executions[executions_before..]
            .iter()
            .any(|(_, thread)| *thread == target),
        "the selected thread's execution: {:?}",
        seen.executions
    );
    assert_eq!(
        seen.learning.len(),
        learning_before,
        "no learning read past the bound"
    );
    assert_eq!(seen.in_flight(), LEARNING_READS_IN_FLIGHT);
    assert!(
        seen.learning.iter().all(|(_, thread)| *thread != target),
        "the learning reads are not the selected thread's own"
    );
    let mut counts = BTreeMap::new();
    for (_, thread) in &seen.learning {
        *counts.entry(thread).or_insert(0) += 1;
    }
    assert!(counts.values().all(|&count| count == 1));
}

/// The sidebar the screenshots are taken of: four Done threads (the learning of "Bulk 00" and
/// "Bulk 02" failed) beside a thread waiting for the user whose learning failed too.
fn capture_screen() -> Screen {
    ROOTS.with_borrow_mut(BTreeMap::clear);
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.questions.clear();
            shared.cache.approvals.clear();
            for n in 0..4 {
                let id = done_thread(n);
                add_thread(shared, &id, &done_title(n), 1_793_900_000_000 - n as u64);
                add_run(shared, &root_of(&id), &id, "done");
            }
            add_thread(shared, "thr-pool-2", "Pool 2", 1_793_899_000_000);
            add_run(shared, "run-thr-pool-2", "thr-pool-2", "waiting_for_user");
        },
    );
    screen.harness.state_mut().selected = Some(ThreadId::new("thr-bulk-00").unwrap());
    screen
}

/// What the core says of a thread of `capture_screen`: the stage of its root's learning.
fn capture_execution(thread: &str) -> ExecutionReply {
    if !thread.starts_with("thr-bulk-") && thread != "thr-pool-2" {
        return execution_of(thread, Vec::new());
    }
    let source = if thread == "thr-pool-2" {
        "run-thr-pool-2".to_owned()
    } else {
        root_of(thread)
    };
    let failed = matches!(thread, "thr-bulk-00" | "thr-bulk-02" | "thr-pool-2");
    let stage = if failed {
        LearningStage::Failed
    } else {
        LearningStage::Done
    };
    execution_of(
        thread,
        vec![LearningStageView {
            source_run: RunId::new(source).unwrap(),
            stage,
        }],
    )
}

impl Screen {
    /// Draws and answers the sidebar's learning reads and the selected thread's own execution
    /// read with `capture_execution` until none is asked.
    fn settle_capture(&mut self, seen: &mut Seen) {
        self.settle_executions(seen, capture_execution);
    }

    /// [`Self::settle_capture`] with the core's answers made by `answer`.
    fn settle_executions(&mut self, seen: &mut Seen, answer: impl Fn(&str) -> ExecutionReply) {
        loop {
            let before = (seen.learning.len(), seen.executions.len());
            self.pump_learning(seen);
            self.answer_learning(seen, &answer);
            let due: Vec<(u64, String)> = seen
                .executions
                .iter()
                .filter(|(tag, _)| !seen.executions_answered.contains(tag))
                .cloned()
                .collect();
            for (tag, thread) in due {
                let reply = FeatureReply::Query(Ok(QueryReply::Execution(answer(&thread))));
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(FeatureId::Execution, tag, reply);
                seen.executions_answered.insert(tag);
            }
            self.harness.run_steps(2);
            if (seen.learning.len(), seen.executions.len()) == before {
                return;
            }
        }
    }

    /// The mark of the row titled `title`: the node named `label` at the height of the title.
    fn mark_of_row(&self, title: &str, label: &str) -> egui::Rect {
        let row = self.harness.get_by_label(title).rect();
        self.harness
            .query_all_by_label(label)
            .map(|node| node.rect())
            .find(|mark| mark.center().y > row.top() && mark.center().y < row.bottom())
            .unwrap_or_else(|| panic!("no {label:?} on the row {title:?}"))
    }
}

// Given: four Done threads, two of which failed to learn, and a waiting thread that failed to
//        learn too; "Bulk 00" (failed) is selected, so the Agents tab reads its execution
// When: the window is drawn, and the pointer rests on the mark of the Done row "Bulk 02"
//       whose learning failed
// Then: the frames are saved to EVORCH_CORE_CLIENT_CAPTURE for the pull request
#[test]
fn capture_the_sidebar_beside_a_failed_learning() {
    let mut screen = capture_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.settle_capture(&mut seen);
    screen.harness.run_steps(4);
    screen.capture("learning-sidebar");
    let label = ["Learning failed or interrupted", "Thread status: Done"]
        .into_iter()
        .find(|label| screen.harness.query_all_by_label(label).next().is_some())
        .unwrap();
    let mark = screen.mark_of_row("Bulk 02", label);
    screen
        .harness
        .event(egui::Event::PointerMoved(mark.center()));
    screen.harness.run_steps(30);
    screen.capture("learning-sidebar-hover");
}

const IDLE_MARK: &str = "Thread status: Idle — the turn is done; send a message to continue";

/// "Bulk 00" (selected) and "Bulk 01" are Done; "Bulk 02" and "Bulk 03" finished a turn and
/// wait for the next message.
fn bulb_screen() -> Screen {
    ROOTS.with_borrow_mut(BTreeMap::clear);
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.questions.clear();
            shared.cache.approvals.clear();
            for n in 0..4 {
                let id = done_thread(n);
                add_thread(shared, &id, &done_title(n), 1_793_900_000_000 - n as u64);
                if n < 2 {
                    add_run(shared, &root_of(&id), &id, "done");
                } else {
                    let run: RunSummary = view(json!({
                        "id": root_of(&id), "thread": id, "role": "orchestrator",
                        "phase": "waiting_for_user", "waiting_kind": "turn_completed",
                        "revision": "4",
                    }));
                    shared.cache.runs.insert(root_of(&id), run);
                }
            }
        },
    );
    screen.harness.state_mut().selected = Some(ThreadId::new("thr-bulk-00").unwrap());
    screen
}

/// The core's answers with the learning of each "Bulk" thread at the stage of `stages`.
fn stages(stages: [LearningStage; 4]) -> impl Fn(&str) -> ExecutionReply {
    move |thread| {
        let Some(n) = thread.strip_prefix("thr-bulk-") else {
            return execution_of(thread, Vec::new());
        };
        execution_of(
            thread,
            vec![LearningStageView {
                source_run: RunId::new(root_of(thread)).unwrap(),
                stage: stages[n.parse::<usize>().unwrap()],
            }],
        )
    }
}

/// The learning and state marks of the row titled `title`, left to right.
fn row_marks(screen: &Screen, title: &str) -> Vec<String> {
    let row = screen.harness.get_by_label(title).rect();
    let mut marks: Vec<(f32, String)> = [
        "Idle · Learning in progress: waiting",
        "Done · Learning in progress: extracting",
        "Done · Learning in progress: reviewing",
        FAILED_MARK,
        IDLE_MARK,
        "Thread status: Done",
    ]
    .into_iter()
    .flat_map(|label| {
        screen
            .harness
            .query_all_by_label(label)
            .map(|mark| mark.rect())
            .filter(|mark| mark.center().y > row.top() && mark.center().y < row.bottom())
            .map(move |mark| (mark.left(), label.to_owned()))
    })
    .collect();
    marks.sort_by(|a, b| a.0.total_cmp(&b.0));
    marks.into_iter().map(|(_, label)| label).collect()
}

// Given: two Done threads (one selected) and two idle ones, the learning of three of them in
//        progress and of one finished
// When: the reads are answered with no click on any row, the pointer rests on a bulb, and the
//       core then says the jobs ended, one of them failed
// Then: each row in progress shows the bulb with its state and stage for its state mark, selected or
//       not; the bulbs go when the jobs end, a failed one leaving what it left before
#[test]
fn a_learning_in_progress_shows_a_bulb_until_its_job_ends() {
    use LearningStage::{Done, Extracting, Failed, Reviewing, Waiting};
    let mut screen = bulb_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.settle_executions(&mut seen, stages([Extracting, Reviewing, Waiting, Done]));
    screen.harness.run_steps(4);

    let done = "Thread status: Done";
    assert_eq!(
        row_marks(&screen, "Bulk 00"),
        ["Done · Learning in progress: extracting"],
        "selected"
    );
    assert_eq!(
        row_marks(&screen, "Bulk 01"),
        ["Done · Learning in progress: reviewing"]
    );
    assert_eq!(
        row_marks(&screen, "Bulk 02"),
        ["Idle · Learning in progress: waiting"]
    );
    assert_eq!(row_marks(&screen, "Bulk 03"), [IDLE_MARK]);

    screen.capture("learning-bulb");
    let label = "Done · Learning in progress: reviewing";
    let bulb = screen.mark_of_row("Bulk 01", label);
    screen
        .harness
        .event(egui::Event::PointerMoved(bulb.center()));
    screen.harness.run_steps(30);
    assert_eq!(
        screen.harness.query_all_by_label(label).count(),
        2,
        "the bulb and its hover text"
    );
    screen.capture("learning-bulb-hover");
    // Off the row: the failure's mark, which takes the bulb's place, has a hover text too.
    screen.harness.event(egui::Event::PointerGone);

    {
        let mut shared = screen.shared.lock().unwrap();
        for n in 0..3 {
            shared.features.event(&changed(&done_thread(n)));
        }
    }
    screen.settle_executions(&mut seen, stages([Done, Failed, Done, Done]));
    screen.harness.run_steps(4);
    assert_eq!(row_marks(&screen, "Bulk 00"), [done]);
    assert_eq!(row_marks(&screen, "Bulk 01"), [FAILED_MARK]);
    assert_eq!(row_marks(&screen, "Bulk 02"), [IDLE_MARK]);
    assert_eq!(row_marks(&screen, "Bulk 03"), [IDLE_MARK]);
}

const FAILED_MARK: &str = "Learning failed or interrupted";

fn marks_of(screen: &Screen, title: &str) -> Vec<&'static str> {
    let row = screen.harness.get_by_label(title).rect();
    [FAILED_MARK, "Thread status: Done"]
        .into_iter()
        .flat_map(|label| {
            screen
                .harness
                .query_all_by_label(label)
                .filter(|mark| {
                    mark.rect().center().y > row.top() && mark.rect().center().y < row.bottom()
                })
                .map(move |_| label)
        })
        .collect()
}

// Given: Done threads, two of whose learning failed (one of them selected, one not), a Done
//        thread whose learning went well, and a thread waiting for the user whose learning
//        failed
// When: the window is drawn and the reads are answered, with no click on any row
// Then: L2/L3/L5: the failed Done rows, the unselected one too, show the muted warning named
//       "Learning failed or interrupted" in the check's place, the other Done rows keep their
//       check, the waiting thread shows what it did before, and the Subagents tab has no line
//       about the failed learning
#[test]
fn a_failed_learning_marks_its_done_row_selected_or_not_and_leaves_the_rest() {
    let mut screen = capture_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.settle_capture(&mut seen);
    screen.harness.run_steps(4);

    assert_eq!(marks_of(&screen, "Bulk 00"), [FAILED_MARK], "selected");
    assert_eq!(marks_of(&screen, "Bulk 02"), [FAILED_MARK], "not selected");
    assert_eq!(marks_of(&screen, "Bulk 01"), ["Thread status: Done"]);
    assert_eq!(marks_of(&screen, "Bulk 03"), ["Thread status: Done"]);
    assert!(
        marks_of(&screen, "Pool 2").is_empty(),
        "a waiting thread is neither Done nor marked"
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("Learning from")
            .is_none(),
        "the Subagents tab has no line for a failed learning"
    );
    assert_eq!(
        screen.harness.query_all_by_label(FAILED_MARK).count(),
        2,
        "only the two Done rows"
    );
}

// Given: a Done row marked for the failure of its root's learning
// When: the thread gets a new root run, the core names it in the detail, and its learning has
//       not failed; then a new session replaces the projection
// Then: L4: the row shows the check again with the new root, and after the new session the
//       mark returns once the reads are answered, not before
#[test]
fn the_mark_follows_the_root_and_comes_back_after_a_new_session() {
    let mut screen = capture_screen();
    let mut seen = Seen::default();
    screen.show_every_family();
    screen.settle_capture(&mut seen);
    assert_eq!(marks_of(&screen, "Bulk 02"), [FAILED_MARK]);

    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.runs.remove(&root_of("thr-bulk-02"));
        add_run(&mut shared, "run-bulk-02-next", "thr-bulk-02", "done");
        ROOTS.with_borrow_mut(|roots| {
            roots.insert("thr-bulk-02".into(), "run-bulk-02-next".into());
        });
        shared.features.event(&UiEvent::Workspace(
            workbench_protocol::namespaces::WorkspaceEvent::WorkspaceChanged {
                revision: workbench_protocol::wire::Revision(9),
            },
        ));
    }
    screen.settle_capture(&mut seen);
    assert_eq!(
        marks_of(&screen, "Bulk 02"),
        ["Thread status: Done"],
        "the new root's learning was read and did not fail"
    );

    screen
        .shared
        .lock()
        .unwrap()
        .features
        .begin_session(&[], Vec::new());
    screen.harness.run_steps(2);
    let reads = seen.learning.len();
    screen.pump_learning(&mut seen);
    assert!(
        seen.learning.len() > reads,
        "the rows read their learning again"
    );
    assert_eq!(
        marks_of(&screen, "Bulk 00"),
        ["Thread status: Done"],
        "nothing is marked before the new session's answer"
    );
    screen.settle_capture(&mut seen);
    assert_eq!(marks_of(&screen, "Bulk 00"), [FAILED_MARK]);
}

/// A row of the narrow Web's list: its title, the phase and waiting kind of its root run (none
/// for a thread that never ran), and the state the core's summary of the thread says.
type NarrowRow = (
    &'static str,
    Option<(&'static str, Option<&'static str>)>,
    &'static str,
);

/// Replaces the fixture's threads with `rows`, newest first, as the threads "thr-bulk-NN".
fn only_rows(shared: &mut Shared, rows: &[NarrowRow]) {
    shared.cache.questions.clear();
    shared.cache.approvals.clear();
    shared.cache.threads.clear();
    shared.cache.runs.clear();
    for (n, (title, root, state)) in rows.iter().enumerate() {
        let id = done_thread(n);
        let thread: ThreadSummary = view(json!({
            "id": id, "project": "proj-1", "title": title, "state": state,
            "revision": "3", "updated_at": (1_793_900_000_000 - n as u64).to_string(),
            "tree": {"family": id, "root_run": root.map(|_| root_of(&id))},
        }));
        shared.cache.threads.insert(id.clone(), thread);
        if let Some((phase, waiting)) = root {
            let run: RunSummary = view(json!({
                "id": root_of(&id), "thread": id, "role": "orchestrator",
                "phase": phase, "waiting_kind": waiting, "revision": "4",
            }));
            shared.cache.runs.insert(root_of(&id), run);
        }
    }
}

/// The narrow Web's list of proj-1's threads, which are `rows`, in a window `width` wide.
fn narrow_rows_screen(width: f32, rows: &[NarrowRow]) -> Screen {
    ROOTS.with_borrow_mut(BTreeMap::clear);
    let route = crate::core_client::web_shell::Route::Threads(ProjectId::new("proj-1").unwrap());
    super::web_shell::web_screen_from(
        egui::vec2(width, 844.0),
        crate::core_client::web_shell::WebShell::default().with_route(route),
        |shared| only_rows(shared, rows),
    )
}

/// A root that finished its turn: the core's summary of its thread still says running.
const BETWEEN_TURNS: Option<(&str, Option<&str>)> =
    Some(("waiting_for_user", Some("turn_completed")));
const FINISHED: Option<(&str, Option<&str>)> = Some(("done", None));

// Given: the narrow list with two Done threads and two between turns, the learning of three in
//        progress and of one finished
// When: the reads are answered with no press on any row, and the core then says the jobs
//       ended, one of them failed
// Then: each row in progress says its stage in the state's place, and names the state and stage
//       to a screen reader; the state comes back when the job ends, and a failure says so
#[test]
fn the_narrow_list_says_the_stage_of_a_learning_until_its_job_ends() {
    use LearningStage::{Done, Extracting, Failed, Reviewing, Waiting};
    let rows = [
        ("Bulk 00", FINISHED, "idle"),
        ("Bulk 01", FINISHED, "idle"),
        ("Bulk 02", BETWEEN_TURNS, "running"),
        ("Bulk 03", BETWEEN_TURNS, "running"),
    ];
    let mut screen = narrow_rows_screen(390.0, &rows);
    let mut seen = Seen::default();
    screen.settle_executions(&mut seen, stages([Extracting, Reviewing, Waiting, Done]));
    screen.harness.run_steps(4);
    for (row, text) in [
        (
            "Bulk 00, Done · Learning in progress: extracting",
            "extracting",
        ),
        (
            "Bulk 01, Done · Learning in progress: reviewing",
            "reviewing",
        ),
        (
            "Bulk 02, Idle · Learning in progress: waiting",
            "Learning: waiting",
        ),
        ("Bulk 03, Idle", "Idle"),
    ] {
        screen.mark_of_row(row, text);
    }

    {
        let mut shared = screen.shared.lock().unwrap();
        for n in 0..3 {
            shared.features.event(&changed(&done_thread(n)));
        }
    }
    screen.settle_executions(&mut seen, stages([Done, Failed, Done, Done]));
    screen.harness.run_steps(4);
    for (row, text) in [
        ("Bulk 00, Done", "Done"),
        ("Bulk 01, Done · Learning failed", "Learning failed"),
        ("Bulk 02, Idle", "Idle"),
        ("Bulk 03, Idle", "Idle"),
    ] {
        screen.mark_of_row(row, text);
    }
    assert!(
        screen
            .harness
            .query_by_label_contains("Learning in progress")
            .is_none()
    );
}

// Given: the narrow list of more Done threads than the screen shows
// When: it is drawn, and every read answered; then drawn again
// Then: only rows in sight asked for their learning, each once, and drawing again asks nothing
#[test]
fn the_narrow_list_reads_the_learning_of_the_rows_in_sight_once() {
    let titles: Vec<&'static str> = (0..DONE).map(|n| &*done_title(n).leak()).collect();
    let rows: Vec<NarrowRow> = titles
        .iter()
        .map(|title| (*title, FINISHED, "idle"))
        .collect();
    let mut screen = narrow_rows_screen(390.0, &rows);
    let mut seen = Seen::default();
    screen.settle_executions(&mut seen, learning_of);
    let asked = seen.asked_set();
    assert_eq!(asked.len(), seen.learning.len(), "no thread asked twice");
    assert!(asked.contains(&done_thread(0)));
    for (n, title) in titles.iter().enumerate() {
        let shown = screen
            .harness
            .query_by_label_contains(&format!("{title}, "))
            .is_some_and(|row| row.rect().top() < 844.0);
        assert!(shown || !asked.contains(&done_thread(n)), "{title} asked");
    }
    for _ in 0..5 {
        screen.harness.run_steps(2);
        screen.settle_executions(&mut seen, learning_of);
    }
    assert_eq!(seen.learning.len(), asked.len());
}

// Given: threads whose root run stands in each way, all of which the core's summary calls
//        running while a live root is there
// When: the same threads are drawn by the sidebar and by the narrow list
// Then: the narrow row says in words what the sidebar's row marks; a thread between turns is
//       Idle and not Running
#[test]
fn the_narrow_list_says_the_state_the_sidebar_marks() {
    let cases: [(NarrowRow, &str, &str); 6] = [
        (
            ("Working", Some(("running", None)), "running"),
            "Thread status: Running",
            "Running",
        ),
        (
            ("Between turns", BETWEEN_TURNS, "running"),
            IDLE_MARK,
            "Idle",
        ),
        (
            ("Finished", FINISHED, "idle"),
            "Thread status: Done",
            "Done",
        ),
        (
            ("Broken", Some(("failed", None)), "idle"),
            "Thread status: Failed",
            "Failed",
        ),
        (
            ("Halted", Some(("cancelled", None)), "idle"),
            "Thread status: Stopped — send a message or use the Continue button with an empty composer to resume",
            "Stopped",
        ),
        (
            (
                "Blocked",
                Some(("waiting_for_user", Some("blocking_questions"))),
                "running",
            ),
            "Thread status: Needs you — a question is waiting for an answer",
            "Needs you",
        ),
    ];
    let rows = cases.map(|(row, ..)| row);
    let mut wide = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| only_rows(shared, &rows),
    );
    wide.harness.state_mut().selected = None;
    wide.show_every_family();
    wide.settle_executions(&mut Seen::default(), |thread| execution_of(thread, vec![]));
    let mut narrow = narrow_rows_screen(390.0, &rows);
    narrow.settle_executions(&mut Seen::default(), |thread| execution_of(thread, vec![]));
    for ((title, ..), mark, words) in cases {
        wide.mark_of_row(title, mark);
        narrow.mark_of_row(&format!("{title}, {words}"), words);
    }
}

// Given: Done threads with their learning in progress, one of which asks the person a question
//        and one waits for an approval, and one whose root works again
// When: the narrow list is drawn
// Then: those rows keep their state, and only the remaining one says its learning
#[test]
fn a_narrow_row_that_works_or_needs_the_person_keeps_its_state() {
    let rows = [
        ("Bulk 00", FINISHED, "waiting_for_user"),
        ("Bulk 01", FINISHED, "waiting_for_approval"),
        ("Bulk 02", Some(("running", None)), "running"),
        ("Bulk 03", FINISHED, "idle"),
    ];
    let mut screen = narrow_rows_screen(390.0, &rows);
    screen.settle_executions(&mut Seen::default(), stages([LearningStage::Extracting; 4]));
    screen.harness.run_steps(4);
    for row in [
        "Bulk 00, Needs you",
        "Bulk 01, Needs you",
        "Bulk 02, Running",
        "Bulk 03, Done · Learning in progress: extracting",
    ] {
        screen.harness.get_by_label(row);
    }
}

const LONG_TITLE: &str =
    "Investigate why the nightly storage migration test times out on slow disks";

// Given: narrow lists of two widths whose rows have a title too long for them, in each state a
//        mark of its own stands for
// When: they are drawn
// Then: between the cut title and the words at the row's end there is room for the mark
#[test]
fn a_long_title_leaves_room_for_the_mark_of_a_narrow_row() {
    use LearningStage::{Done, Extracting, Failed};
    let rows = [
        (LONG_TITLE, FINISHED, "idle"),
        (LONG_TITLE, FINISHED, "idle"),
        (LONG_TITLE, BETWEEN_TURNS, "running"),
        (LONG_TITLE, Some(("running", None)), "running"),
    ];
    for width in [390.0, 320.0] {
        let mut screen = narrow_rows_screen(width, &rows);
        screen.settle_executions(
            &mut Seen::default(),
            stages([Extracting, Failed, Done, Done]),
        );
        screen.harness.run_steps(4);
        let spacing = screen.harness.ctx.global_style().spacing.item_spacing.x;
        let titles: Vec<egui::Rect> = screen
            .harness
            .query_all_by_label(LONG_TITLE)
            .map(|title| title.rect())
            .collect();
        assert_eq!(titles.len(), rows.len());
        for (text, mark) in [
            ("extracting", crate::panes::phase_glyph::GLYPH_SIZE),
            ("Learning failed", crate::panes::phase_glyph::GLYPH_SIZE),
            ("Idle", crate::theme::tokens::DOT_SIZE),
            ("Running", crate::theme::tokens::DOT_SIZE),
        ] {
            let words = screen.harness.get_by_label(text).rect();
            let title = titles
                .iter()
                .find(|title| title.y_range().contains(words.center().y))
                .expect("the title of the row");
            assert!(
                title.right() + spacing + mark <= words.left(),
                "{width} {text}: {title:?} {words:?}"
            );
        }
    }
}

// Given: the rows of the issue's design, on a phone and on a small one, and in the sidebar
// Then: the frames are saved to EVORCH_CORE_CLIENT_CAPTURE for the pull request
#[test]
fn capture_the_learning_of_the_rows() {
    use LearningStage::{Done, Extracting, Failed, Reviewing, Waiting};
    let stages = [
        Done, Waiting, Extracting, Reviewing, Reviewing, Done, Done, Failed, Done,
    ];
    let rows: [NarrowRow; 9] = [
        ("Fix login redirect", Some(("running", None)), "running"),
        ("Plan the settings page", BETWEEN_TURNS, "running"),
        ("Release checklist", BETWEEN_TURNS, "running"),
        ("Auth regression tests", FINISHED, "idle"),
        (LONG_TITLE, FINISHED, "idle"),
        ("Update the dependency notes", BETWEEN_TURNS, "running"),
        ("Rename the cache module", FINISHED, "idle"),
        ("Tidy the test fixtures", FINISHED, "idle"),
        (
            "Refactor storage writer",
            Some(("waiting_for_user", Some("blocking_questions"))),
            "waiting_for_user",
        ),
    ];
    let answer = |thread: &str| {
        let Some(n) = thread.strip_prefix("thr-bulk-") else {
            return execution_of(thread, Vec::new());
        };
        let stage = stages[n.parse::<usize>().unwrap()];
        execution_of(
            thread,
            vec![LearningStageView {
                source_run: RunId::new(root_of(thread)).unwrap(),
                stage,
            }],
        )
    };
    for width in [390.0, 320.0] {
        let mut screen = narrow_rows_screen(width, &rows);
        screen.settle_executions(&mut Seen::default(), answer);
        screen.harness.run_steps(4);
        screen.capture(&format!("learning-narrow-{width}"));
    }
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            only_rows(shared, &rows);
            // Works until the first frames are drawn, so that its end is an unread report.
            let run = shared.cache.runs.get_mut(&root_of(&done_thread(3)));
            run.unwrap().phase = workbench_protocol::views::RunPhase::Running;
        },
    );
    screen.harness.state_mut().selected = Some(ThreadId::new("thr-bulk-00").unwrap());
    screen.show_every_family();
    screen.harness.run_steps(4);
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .get_mut(&root_of(&done_thread(3)))
        .unwrap()
        .phase = workbench_protocol::views::RunPhase::Done;
    screen.settle_executions(&mut Seen::default(), answer);
    let bulb = screen.mark_of_row(LONG_TITLE, "Done · Learning in progress: reviewing");
    screen.capture("learning-wide");
    screen
        .harness
        .event(egui::Event::PointerMoved(bulb.center()));
    screen.harness.run_steps(30);
    screen.capture("learning-wide-hover");
}
