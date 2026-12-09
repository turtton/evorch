//! The lead's Agents tab over many open lanes with many subagents each, grandchildren and
//! finished ones among them: the same runs in the list, the panes and the Finished band, named
//! by their own names once the core gave them, and read no more than each needs. The core is
//! scripted, and holds the name reads when a test says so.
use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::core_client::cache::RunGeneration;
use crate::core_client::features::execution::NAME_READS_IN_FLIGHT;
use crate::core_client::subagent_panes::{Entry, Scope};

fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// The runs of a world of many lanes, by what the lead's tab shows of them.
struct Many {
    lanes: Vec<Lane>,
    subs: Vec<Sub>,
    /// The runs of the open lanes that work or wait, with the lane thread that owns each.
    running: BTreeMap<&'static str, &'static str>,
    /// The runs of the open lanes that ended.
    finished: BTreeMap<&'static str, &'static str>,
    /// Runs of a closed lane, of another lead's lane, across threads or of no known parent.
    hidden: BTreeSet<&'static str>,
    roots: Vec<&'static str>,
}

impl Many {
    fn shown(&self) -> BTreeMap<&'static str, &'static str> {
        self.running
            .iter()
            .chain(&self.finished)
            .map(|(run, thread)| (*run, *thread))
            .collect()
    }

    fn name_of(&self, run: &str) -> String {
        format!("Name {run}")
    }
}

const KID_PHASES: [&str; 4] = ["running", "waiting_for_user", "done", "running"];

/// `open` open lanes of thr-1, each with `kids` subagents of its root, two subagents under
/// each of them and one more a level further down; a lane whose close stands and one of
/// another lead, with subagents of their own; and, in the first lane's thread, a run whose
/// parent is the root of the second's and one whose parent no run holds.
fn many(open: usize, kids: usize) -> Many {
    let mut world = Many {
        lanes: Vec::new(),
        subs: Vec::new(),
        running: BTreeMap::new(),
        finished: BTreeMap::new(),
        hidden: BTreeSet::new(),
        roots: Vec::new(),
    };
    let lane_of = |thread: String, root: String, closed: bool, lead: &'static str| Lane {
        thread: leak(thread.clone()),
        title: leak(format!("Many lane {thread}")),
        root: leak(root),
        phase: "running",
        waiting_kind: None,
        closed,
        lead,
    };
    let mut lanes = Vec::new();
    for index in 0..open {
        lanes.push((
            lane_of(
                format!("thr-ag-m{index}"),
                format!("mr{index}"),
                false,
                "thr-1",
            ),
            true,
        ));
    }
    lanes.push((
        lane_of("thr-ag-mc".into(), "mrc".into(), true, "thr-1"),
        false,
    ));
    lanes.push((
        lane_of("thr-olane-9".into(), "mrf".into(), false, "thr-7"),
        false,
    ));
    for (lane, open) in lanes {
        world.roots.push(lane.root);
        let prefix = lane.root.trim_start_matches("mr");
        let mut add = |id: String, parent: &'static str, phase: &'static str| {
            let id = leak(id);
            world.subs.push(sub(id, lane.thread, parent, "", phase));
            if !open {
                world.hidden.insert(id);
            } else if matches!(phase, "done" | "failed" | "cancelled") {
                world.finished.insert(id, lane.thread);
            } else {
                world.running.insert(id, lane.thread);
            }
            id
        };
        for kid in 0..kids {
            let phase = KID_PHASES[kid % KID_PHASES.len()];
            let kid_id = add(format!("m{prefix}-{kid}"), lane.root, phase);
            for (grand, phase) in ["running", "done"].into_iter().enumerate() {
                let grand_id = add(format!("m{prefix}-{kid}-{grand}"), kid_id, phase);
                if kid == 0 && grand == 0 {
                    add(format!("m{prefix}-0-0-0"), grand_id, "running");
                }
            }
        }
        world.lanes.push(lane);
    }
    if open >= 2 {
        let thread = world.lanes[0].thread;
        for (id, parent) in [("mx", world.lanes[1].root), ("mu", "ghost")] {
            world.subs.push(sub(id, thread, parent, "", "running"));
            world.hidden.insert(id);
        }
    }
    for sub in &mut world.subs {
        sub.name = leak(format!("Name {}", sub.id));
    }
    world
}

impl Screen {
    fn many_screen(world: &Many) -> Screen {
        world_screen(vec2(1440.0, 2400.0), &world.lanes, &world.subs)
    }

    fn state_runs(&self) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let panes = &self.harness.state().subagents;
        let owned = |entries: &[Entry]| {
            entries
                .iter()
                .map(|entry| (entry.run.to_string(), entry.thread.to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        (owned(panes.running()), owned(panes.finished()))
    }

    fn row_runs(&self) -> Vec<String> {
        self.harness
            .state()
            .subagents
            .list_view()
            .rows
            .iter()
            .map(|row| row.run.to_string())
            .collect()
    }

    /// The panes' headings the tab drew: the run named in `Transcript of …`.
    fn pane_titles(&self) -> Vec<String> {
        self.harness
            .query_all_by_label_contains("Transcript of ")
            .filter_map(|node| {
                node.accesskit_node()
                    .label()
                    .and_then(|label| label.strip_prefix("Transcript of ").map(str::to_owned))
            })
            .collect()
    }

    fn holds(&self, run: &str) -> bool {
        self.harness
            .state()
            .subagents
            .holds(&RunId::new(run).unwrap())
    }

    /// The generation of the history the cache keeps for `run`: none when it keeps none.
    fn generation(&self, run: &str) -> Option<RunGeneration> {
        self.shared.lock().unwrap().cache.run_generation(run)
    }

    /// Takes what the screen queued since: the name reads of lane threads among it count as
    /// asked and are held as the scripted core holds them. Returns the runs they name.
    fn drain_lane_reads(&mut self) -> Vec<String> {
        let mut asked = Vec::new();
        while let Ok(action) = self.actions.try_recv() {
            let Action::Feature(FeatureAction {
                feature: FeatureId::Execution,
                tag,
                request: FeatureRequest::Query(Query::Execution(ExecutionQuery::GetRun(target))),
            }) = action
            else {
                continue;
            };
            NAME_READS.with_borrow_mut(|reads| reads.push((tag, target.clone())));
            HELD_READS.with_borrow_mut(|held| held.push((tag, target.clone())));
            if target.thread.as_str().starts_with("thr-ag-m") {
                asked.push(target.run.to_string());
            }
        }
        asked
    }

    /// One logic pass of a minimized window, as eframe runs it with no UI pass: nothing is
    /// drawn. Returns the lane runs it asked the core to name.
    fn minimized_pass(&mut self) -> Vec<String> {
        let ctx = self.harness.ctx.clone();
        let mut minimized = egui::RawInput::default();
        minimized
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .minimized = Some(true);
        let before = ctx.cumulative_pass_nr();
        let _ = ctx.run_logic(&minimized, |ctx| self.harness.state_mut().logic(ctx));
        assert_eq!(
            ctx.cumulative_pass_nr(),
            before,
            "a logic pass draws nothing"
        );
        self.drain_lane_reads()
    }

    /// Fills the window of name reads with the Agents tab drawn, the core holding them.
    /// Returns how many lane reads are out.
    fn fill_name_window(&mut self, world: &Many) -> usize {
        HOLD_NAMES.set(true);
        self.settle_agents(&world.lanes);
        self.harness.run_steps(4);
        self.settle_agents(&world.lanes);
        let sent = self.lane_name_reads().len();
        assert!(sent > 0 && sent <= NAME_READS_IN_FLIGHT, "{sent} reads");
        assert!(world.shown().len() > 2 * NAME_READS_IN_FLIGHT);
        sent
    }

    /// Answers the held reads and draws, until the core holds none: what is asked meanwhile
    /// stays within the window. Returns the most reads that were out at once.
    fn answer_until_quiet(&mut self, world: &[Lane]) -> usize {
        let mut most = 0;
        self.settle_agents(world);
        for _ in 0..60 {
            let answered = self.answer_held_names();
            self.settle_agents(world);
            most = most.max(HELD_READS.with_borrow(Vec::len));
            if answered == 0 {
                break;
            }
        }
        most
    }

    /// The name reads asked of lane threads, in order.
    fn lane_name_reads(&self) -> Vec<String> {
        NAME_READS.with_borrow(|reads| {
            reads
                .iter()
                .filter(|(_, target)| target.thread.as_str().starts_with("thr-ag-m"))
                .map(|(_, target)| target.run.to_string())
                .collect()
        })
    }

    /// Answers every name read the scripted core held, with the names it gives.
    fn answer_held_names(&mut self) -> usize {
        let held = HELD_READS.take();
        for (tag, target) in &held {
            let reply = FeatureReply::Query(Ok(run_reply(target)));
            self.shared
                .lock()
                .unwrap()
                .features
                .reply(FeatureId::Execution, *tag, reply);
        }
        held.len()
    }

    /// Settles until nothing is asked, keeping the history reads the tab sent.
    fn settle_collecting_history(&mut self, world: &[Lane]) -> BTreeSet<(String, String)> {
        let mut history = BTreeSet::new();
        for _ in 0..6 {
            let (_, others) = self.settle_agents_sending(world);
            let before = history.len();
            for action in others {
                if let Action::History(thread, Some((run, _)), _) = action {
                    history.insert((thread.to_string(), run.to_string()));
                }
            }
            if history.len() == before {
                break;
            }
        }
        history
    }

    /// Opens the Finished dropdown of `count` candidates, all unread.
    fn open_band(&mut self, count: usize) {
        self.harness.get_by_label(&band_label(count, count)).click();
        self.harness.run_steps(3);
    }

    /// What the band offers: the candidates' accessible names, with how each ended.
    fn candidate_label(&self, name: &str) -> bool {
        [", unread", ""].into_iter().any(|unread| {
            self.harness
                .query_by_label(&format!(
                    "{name}, {}{unread}",
                    phase_hint(ThreadRunPhase::Done)
                ))
                .is_some()
        })
    }
}

fn strings(runs: impl IntoIterator<Item = &'static str>) -> BTreeSet<String> {
    runs.into_iter().map(str::to_owned).collect()
}

// Given: three open lanes of thr-1 with thirteen subagents each (grandchildren and a third
//        level among them, some ended), a lane whose close stands, another lead's lane, a run
//        whose parent is another lane's root and one whose parent nothing holds
// When: the Agents tab is drawn on All, This thread and Lanes
// Then: the rows, the stacked panes and the Finished candidates are the same runs: every
//       subagent under a current root at any depth, once, placed by its own phase and read
//       through the lane thread that owns it; no root and none of the others is in any of the
//       three; Lanes lists them without the lead's own, This thread none of them
#[test]
fn many_lanes_show_every_descendant_once_in_the_list_the_panes_and_the_band() {
    let world = many(3, 4);
    assert!(world.shown().len() > 3 * NAME_READS_IN_FLIGHT);
    let mut screen = Screen::many_screen(&world);
    screen.settle_agents(&world.lanes);

    for scope in [Scope::All, Scope::Lanes] {
        screen.pick_scope(scope.label());
        screen.settle_agents(&world.lanes);
        screen.reveal_rows();
        let (running, finished) = screen.state_runs();
        let owned = |expected: &BTreeMap<&'static str, &'static str>| -> BTreeMap<String, String> {
            expected
                .iter()
                .map(|(run, thread)| ((*run).to_owned(), (*thread).to_owned()))
                .collect()
        };
        assert_eq!(running, owned(&world.running), "{scope:?}: the panes");
        assert_eq!(
            finished,
            owned(&world.finished),
            "{scope:?}: the candidates"
        );
        let mut rows = screen.row_runs();
        assert_eq!(
            rows.len(),
            world.shown().len(),
            "{scope:?}: each run is one row"
        );
        rows.sort();
        assert_eq!(
            rows.into_iter().collect::<BTreeSet<_>>(),
            strings(world.shown().keys().copied()),
            "{scope:?}: the rows"
        );
        for hidden in world.hidden.iter().chain(&world.roots) {
            assert!(
                !running.contains_key(*hidden)
                    && !finished.contains_key(*hidden)
                    && !screen.row_runs().iter().any(|run| run == hidden),
                "{scope:?}: {hidden} is shown"
            );
        }
        assert_eq!(
            screen.harness.state().subagents.finished().len(),
            world.finished.len()
        );
        for lane in world
            .lanes
            .iter()
            .filter(|lane| !lane.closed && lane.lead == "thr-1")
        {
            let count = world
                .shown()
                .values()
                .filter(|thread| **thread == lane.thread)
                .count();
            assert_eq!(
                screen.count(&format!("Lane · {}", lane.title)),
                count,
                "{scope:?}: each row says which lane it belongs to"
            );
        }
        screen.open_band(world.finished.len());
        for name in world.finished.keys().map(|run| world.name_of(run)) {
            assert!(
                screen.candidate_label(&name),
                "{scope:?}: {name} is offered"
            );
        }
        screen.harness.key_press(egui::Key::Escape);
    }
    let sample = "m0-0-0-0";
    assert_eq!(world.running.get(sample), Some(&"thr-ag-m0"));

    screen.pick_scope("This thread");
    screen.settle_agents(&world.lanes);
    let (running, finished) = screen.state_runs();
    assert!(running.is_empty() && finished.is_empty());
    assert!(screen.row_runs().is_empty());
}

// Given: the same world, and a core that holds the name reads
// When: the tab is drawn, frames pass, and then the names are answered a few at a time
// Then: while they are held, the list rows, the pane headings and the Finished candidates all
//       say the run's id, never a lane's title, and no more than NAME_READS_IN_FLIGHT reads
//       are out however many frames pass; each run is asked once, none of the roots or of the
//       runs that are not shown is asked, and once answered the three places say the run's own
//       name
#[test]
fn a_run_is_named_by_its_id_until_the_core_answers_and_asked_once() {
    let world = many(3, 4);
    let mut screen = Screen::many_screen(&world);
    HOLD_NAMES.set(true);
    screen.settle_agents(&world.lanes);
    screen.harness.run_steps(6);
    screen.settle_agents(&world.lanes);

    assert_eq!(
        NAME_READS.with_borrow(Vec::len),
        NAME_READS_IN_FLIGHT,
        "a full window of reads is out and no more"
    );
    screen.reveal_rows();
    for run in world.shown().keys() {
        assert!(
            screen.count(run) > 0,
            "{run} is a row under its id before it is named"
        );
        assert_eq!(screen.count(&world.name_of(run)), 0, "{run}");
    }
    let titles = screen.pane_titles();
    assert!(!titles.is_empty(), "panes are drawn");
    assert!(
        titles
            .iter()
            .all(|title| world.running.contains_key(title.as_str())),
        "a pane's heading is the run's id: {titles:?}"
    );
    let pane = titles[0].clone();
    screen.open_band(world.finished.len());
    for run in world.finished.keys() {
        assert!(
            screen.candidate_label(run),
            "{run} is offered under its id before it is named"
        );
    }
    screen.harness.key_press(egui::Key::Escape);
    for lane in &world.lanes {
        assert_eq!(screen.count(lane.title), 0, "a lane's title names no run");
    }

    let mut most = 0;
    for _ in 0..40 {
        let answered = screen.answer_held_names();
        screen.settle_agents(&world.lanes);
        most = most.max(HELD_READS.with_borrow(Vec::len));
        if answered == 0 {
            break;
        }
    }
    assert!(
        most <= NAME_READS_IN_FLIGHT,
        "{most} reads were out at once"
    );
    let reads = screen.lane_name_reads();
    assert_eq!(
        reads.len(),
        reads.iter().collect::<BTreeSet<_>>().len(),
        "no run is asked twice"
    );
    assert_eq!(
        reads.iter().cloned().collect::<BTreeSet<_>>(),
        strings(world.shown().keys().copied()),
        "exactly the shown runs are asked: no root, no hidden one"
    );

    for run in world.shown().keys() {
        assert!(screen.count(&world.name_of(run)) > 0, "{run} is named");
        assert_eq!(
            screen.count(run),
            0,
            "{run} is not shown by its id any more"
        );
    }
    let titles = screen.pane_titles();
    assert!(
        titles.contains(&world.name_of(&pane)) && !titles.contains(&pane),
        "the pane of {pane} goes from its id to its name: {titles:?}"
    );
    assert!(
        titles
            .iter()
            .all(|title| title.starts_with("Name ") && world.running.contains_key(&title[5..])),
        "a pane's heading is the run's name: {titles:?}"
    );
    screen.open_band(world.finished.len());
    for run in world.finished.keys() {
        assert!(screen.candidate_label(&world.name_of(run)), "{run}");
    }
    screen.harness.key_press(egui::Key::Escape);

    screen.pick_scope("This thread");
    screen.settle_agents(&world.lanes);
    screen.pick_scope("All");
    screen.settle_agents(&world.lanes);
    assert_eq!(
        screen.lane_name_reads().len(),
        reads.len(),
        "a filter that comes back asks nothing again"
    );
}

// Given: the same world, with the Agents tab behind the Working note tab
// When: frames pass and the cache gains a subagent of an open lane, and then the Agents tab is
//       brought to the front, and sent behind again with one more run
// Then: nothing of the lanes' subagents is named or read while it is hidden; shown, it names
//       each of them once; hidden again, the new run is not asked
#[test]
fn a_hidden_agents_tab_asks_for_no_names_and_no_history() {
    let world = many(3, 4);
    let mut screen = Screen::many_screen(&world);
    screen.harness.get_by_label("Working note tab").click();
    screen.harness.run_steps(3);
    let history = screen.settle_collecting_history(&world.lanes);
    let late = child("m0-late", "thr-ag-m0", "mr0", "", "running")["summary"].clone();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("m0-late".into(), view(late));
    let more = screen.settle_collecting_history(&world.lanes);
    assert!(screen.lane_name_reads().is_empty());
    assert!(
        history
            .iter()
            .chain(&more)
            .all(|(thread, _)| thread == "thr-1"),
        "{history:?}"
    );

    screen.harness.get_by_label("Agents tab").click();
    screen.harness.run_steps(3);
    let shown = screen.settle_collecting_history(&world.lanes);
    let reads = screen.lane_name_reads();
    assert_eq!(
        reads.iter().cloned().collect::<BTreeSet<_>>(),
        strings(world.shown().keys().copied().chain(["m0-late"]))
    );
    assert_eq!(reads.len(), world.shown().len() + 1);
    assert!(shown.iter().any(|(thread, _)| thread == "thr-ag-m0"));

    screen.harness.get_by_label("Working note tab").click();
    screen.harness.run_steps(3);
    let later = child("m1-late", "thr-ag-m1", "mr1", "", "running")["summary"].clone();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("m1-late".into(), view(later));
    screen.settle_collecting_history(&world.lanes);
    assert_eq!(
        screen.lane_name_reads().len(),
        reads.len(),
        "hidden again, the new run is not asked"
    );
}

// Given: the same world, and a core that holds the name reads, the window of them full
// When: the Agents tab is sent behind the Working note tab, and then the held reads are answered
// Then: no further name is asked of the lanes' subagents however many frames pass: what the tab
//       wanted while it was shown is not asked for once it is hidden; brought forward again,
//       it asks for the names still missing
#[test]
fn names_wanted_while_shown_are_not_asked_once_the_tab_is_hidden() {
    let world = many(3, 4);
    let mut screen = Screen::many_screen(&world);
    HOLD_NAMES.set(true);
    screen.settle_agents(&world.lanes);
    screen.harness.run_steps(4);
    screen.settle_agents(&world.lanes);
    let sent = screen.lane_name_reads().len();
    assert!(
        sent > 0 && sent <= NAME_READS_IN_FLIGHT,
        "{sent} reads are out"
    );
    assert!(HELD_READS.with_borrow(Vec::len) >= sent);

    screen.harness.get_by_label("Working note tab").click();
    screen.harness.run_steps(4);
    HOLD_NAMES.set(false);
    assert!(screen.answer_held_names() >= sent);
    screen.settle_agents(&world.lanes);
    screen.harness.run_steps(4);
    screen.settle_agents(&world.lanes);
    assert_eq!(
        screen.lane_name_reads().len(),
        sent,
        "the window freed while the tab is hidden is not filled"
    );

    screen.harness.get_by_label("Agents tab").click();
    screen.harness.run_steps(3);
    screen.settle_agents(&world.lanes);
    let reads = screen.lane_name_reads();
    assert_eq!(
        reads.iter().cloned().collect::<BTreeSet<_>>(),
        strings(world.shown().keys().copied()),
        "shown again, every name still missing is asked for"
    );
    assert_eq!(reads.len(), world.shown().len(), "none twice");
}

// Given: the same world, the window of name reads full with the Agents tab drawn, and a run
//        tab's own read of another run waiting to leave
// When: the window minimizes, the core answers the held reads, and eframe runs logic passes
//       only, drawing nothing
// Then: the passes ask for the run tab's run and for none of the lanes' subagents, with no more
//       than the window out; drawn again, the tab asks for what is still missing, none twice
#[test]
fn a_minimized_window_asks_for_no_name_the_agents_tab_wanted_while_drawn() {
    let world = many(3, 4);
    let mut screen = Screen::many_screen(&world);
    let sent = screen.fill_name_window(&world);
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .execution_mut()
        .unwrap()
        .want_name(
            ThreadId::new("thr-ag-m0").unwrap(),
            RunId::new("ind-1").unwrap(),
        );

    assert!(screen.answer_held_names() >= sent, "the window is free");
    let mut asked = Vec::new();
    for _ in 0..6 {
        asked.extend(screen.minimized_pass());
        assert!(HELD_READS.with_borrow(Vec::len) <= NAME_READS_IN_FLIGHT);
    }
    assert_eq!(
        asked,
        ["ind-1"],
        "only the run tab's read leaves, and once, while nothing is drawn"
    );
    screen.answer_held_names();
    for _ in 0..4 {
        assert!(screen.minimized_pass().is_empty());
    }

    let most = screen.answer_until_quiet(&world.lanes);
    assert!(
        most <= NAME_READS_IN_FLIGHT,
        "{most} reads were out at once"
    );
    let reads = screen.lane_name_reads();
    assert_eq!(
        reads.len(),
        reads.iter().collect::<BTreeSet<_>>().len(),
        "no run is asked twice"
    );
    assert_eq!(
        reads.iter().cloned().collect::<BTreeSet<_>>(),
        strings(world.shown().keys().copied().chain(["ind-1"])),
        "drawn again, the tab asks for every run still missing"
    );
}

// Given: the same world, the Agents tab drawn, and the window of name reads freed before each pass
// When: the Working note tab is brought to the front
// Then: no pass that did not draw the Agents tab asks for a name of a lane's subagent
#[test]
fn the_pass_that_puts_another_tab_in_front_asks_for_no_name() {
    let world = many(3, 4);
    let mut screen = Screen::many_screen(&world);
    screen.fill_name_window(&world);

    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::WorkingNote);
    for _ in 0..5 {
        screen.answer_held_names();
        screen.harness.run_steps(1);
        assert!(
            screen.harness.query_by_label("Agents scope: All").is_none(),
            "the Agents tab is behind the Working note tab"
        );
        let asked = screen.drain_lane_reads();
        assert!(
            asked.is_empty(),
            "a pass without the tab asked for {asked:?}"
        );
    }
}

// Given: the same world, the window of name reads full with the Agents tab drawn, and then the
//        tab behind the Working note tab
// When: the core restarts and answers the held reads of the old session, one with its name and
//       the others as lost, and frames pass without the Agents tab drawn
// Then: nothing is asked again; once the tab is drawn again, the runs whose read was lost are
//       asked once more and the others are not
#[test]
fn a_restart_while_the_agents_tab_is_hidden_asks_for_nothing_until_it_is_drawn() {
    use crate::core_client::features::{FeatureError, HeldReply};
    let world = many(3, 4);
    let mut screen = Screen::many_screen(&world);
    let sent = screen.fill_name_window(&world);
    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::WorkingNote);
    screen.settle_agents(&world.lanes);
    assert_eq!(screen.lane_name_reads().len(), sent);

    let held: Vec<_> = HELD_READS
        .take()
        .into_iter()
        .filter(|(_, target)| target.thread.as_str().starts_with("thr-ag-m"))
        .collect();
    assert!(held.len() == sent && held.len() > 1, "{} held", held.len());
    let answered = held[0].1.run.to_string();
    let lost: BTreeSet<String> = held[1..]
        .iter()
        .map(|(_, target)| target.run.to_string())
        .collect();
    let replies = held
        .iter()
        .enumerate()
        .map(|(index, (tag, target))| HeldReply {
            feature: FeatureId::Execution,
            tag: *tag,
            reply: if index == 0 {
                FeatureReply::Query(Ok(run_reply(target)))
            } else {
                FeatureReply::Query(Err(FeatureError::new("the connection was lost")))
            },
        })
        .collect();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .begin_session(&[], replies);
    for _ in 0..3 {
        screen.settle_agents(&world.lanes);
        assert_eq!(
            screen.lane_name_reads().len(),
            sent,
            "the hidden tab asked after the restart"
        );
    }

    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Execution),
    );
    screen.answer_until_quiet(&world.lanes);
    let reads = screen.lane_name_reads();
    let again: Vec<_> = reads[sent..]
        .iter()
        .filter(|run| lost.contains(*run))
        .collect();
    assert_eq!(
        again.len(),
        lost.len(),
        "each lost read is asked once more: {again:?}"
    );
    assert_eq!(
        reads.iter().filter(|run| **run == answered).count(),
        1,
        "the read that was answered is not asked again"
    );
    assert_eq!(
        reads.iter().cloned().collect::<BTreeSet<_>>(),
        strings(world.shown().keys().copied())
    );
}

// Given: the same world, drawn on All
// When: history is read, a finished candidate is opened, and then the filter, a lane's close and
//       a lane's root change take runs out of the scope
// Then: history is read for the stacked panes' runs and the one open candidate only, each
//       through its lane thread; a candidate that is only offered is not read; a run that left
//       the scope is no longer held
#[test]
fn history_is_read_for_the_panes_and_the_one_open_candidate_and_let_go_with_the_scope() {
    let world = many(3, 4);
    let mut screen = Screen::many_screen(&world);
    let history = screen.settle_collecting_history(&world.lanes);
    let expected: BTreeSet<(String, String)> = world
        .running
        .iter()
        .map(|(run, thread)| ((*thread).to_owned(), (*run).to_owned()))
        .collect();
    let lanes: BTreeSet<_> = history
        .iter()
        .filter(|(thread, _)| thread.starts_with("thr-ag-m"))
        .cloned()
        .collect();
    assert_eq!(
        lanes, expected,
        "the panes' runs, and no finished candidate"
    );

    let open = *world.finished.keys().next_back().unwrap();
    let name = world.name_of(open);
    let band = band_label(world.finished.len(), world.finished.len());
    screen.harness.get_by_label(&band).click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label(&format!(
            "{name}, {}, unread",
            phase_hint(ThreadRunPhase::Done)
        ))
        .click();
    screen.harness.run_steps(3);
    let opened = screen.settle_collecting_history(&world.lanes);
    assert_eq!(
        opened
            .iter()
            .filter(|(thread, _)| thread.starts_with("thr-ag-m"))
            .cloned()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([(world.finished[open].to_owned(), open.to_owned())]),
        "the open candidate is read alone"
    );
    assert!(screen.holds(open));
    let asked = screen
        .lane_name_reads()
        .iter()
        .filter(|run| run.as_str() == open)
        .count();
    assert_eq!(
        asked, 1,
        "the open candidate, named and without a model, is read once in all"
    );
    assert!(screen.generation(open).is_some());
    let kept: Vec<_> = world.running.keys().copied().collect();
    for run in &kept {
        assert!(screen.generation(run).is_some(), "{run} has history");
    }
    let other = world.finished.keys().find(|run| **run != open).unwrap();
    assert!(!screen.holds(other), "an offered candidate is not held");

    screen.pick_scope("This thread");
    screen.settle_agents(&world.lanes);
    for run in world.shown().keys() {
        assert!(!screen.holds(run), "{run} left the scope with the filter");
        assert_eq!(
            screen.generation(run),
            None,
            "{run}: its history is forgotten with the filter"
        );
    }
    screen.pick_scope("All");
    screen.settle_agents(&world.lanes);
    assert!(screen.holds("m0-0") && screen.holds("m2-0"));
    let before: BTreeMap<_, _> = world
        .running
        .keys()
        .map(|run| (*run, screen.generation(run)))
        .collect();
    assert!(
        before.values().all(Option::is_some),
        "history is kept for the panes again"
    );

    let closed = Lane {
        closed: true,
        ..world.lanes[0]
    };
    announce(&mut screen, &closed);
    let mut lanes = world.lanes.clone();
    lanes[0] = closed;
    screen.settle_agents(&lanes);
    for (run, thread) in &world.running {
        assert_eq!(
            screen.holds(run),
            *thread != "thr-ag-m0",
            "{run}: a closed lane's runs are let go, the others kept"
        );
        if *thread == "thr-ag-m0" {
            assert_eq!(
                screen.generation(run),
                None,
                "{run}: its history is forgotten"
            );
        } else {
            assert_eq!(
                screen.generation(run),
                before[run],
                "{run}: the history of a run that stays is the same one"
            );
        }
    }

    let successor = Lane {
        root: "mr1b",
        ..world.lanes[1]
    };
    let mut root = child("mr1b", "thr-ag-m1", "x", "", "running")["summary"].clone();
    root.as_object_mut().unwrap().remove("parent_run");
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("mr1b".into(), view(root));
    lanes[1] = successor;
    screen.settle_agents(&lanes);
    for (run, thread) in &world.running {
        assert_eq!(
            screen.holds(run),
            *thread == "thr-ag-m2",
            "{run}: the old root's runs are let go when the root changes"
        );
        if *thread == "thr-ag-m1" {
            assert_eq!(
                screen.generation(run),
                None,
                "{run}: its history is forgotten"
            );
        } else if *thread == "thr-ag-m2" {
            assert_eq!(screen.generation(run), before[run], "{run}: kept as it was");
        }
    }
}

// Given: worlds of two lanes with two subagents each and of five lanes with six each
// When: the tab is drawn
// Then: the lead asks for the listing of its own thread only, the same listings in both: none
//       is asked to find a lane's subagents, however many lanes and subagents there are
#[test]
fn no_listing_is_asked_to_find_a_lanes_subagents() {
    let mut asked = Vec::new();
    for (open, kids) in [(2, 2), (5, 6)] {
        let world = many(open, kids);
        let mut screen = Screen::many_screen(&world);
        HOLD_NAMES.set(true);
        screen.settle_agents(&world.lanes);
        screen.harness.run_steps(4);
        assert!(screen.row_runs().len() >= open * (kids + 2 * kids));
        let listings = LIST_DETAILS.with_borrow(Clone::clone);
        assert!(
            listings.iter().all(|(thread, _)| thread == "thr-1"),
            "{open} lanes: {listings:?}"
        );
        asked.push(listings);
    }
    assert_eq!(
        asked[0], asked[1],
        "the listings do not grow with the lanes"
    );
}
