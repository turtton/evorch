use std::collections::{BTreeMap, BTreeSet};

use super::scope::{LaneSource, Placement, lane_root_placement};
use super::*;
use crate::core_client::features::lanes::LaneState;
use workbench_protocol::lane_management::LaneManagementPolicy;
use workbench_protocol::namespaces::lanes::LaneSummary;
use workbench_protocol::views::{RunPhase, RunSummary, ThreadSummary};

fn run(id: &str, thread: &str, parent: Option<&str>, phase: &str) -> RunSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "thread": thread, "parent_run": parent, "role": "worker",
        "phase": phase, "revision": "1",
    }))
    .unwrap()
}

fn waiting(id: &str, thread: &str, kind: Option<&str>) -> RunSummary {
    let mut summary = run(id, thread, None, "waiting_for_user");
    summary.waiting_kind = kind.map(|kind| serde_json::from_value(kind.into()).unwrap());
    summary
}

fn cache(runs: &[RunSummary]) -> Cache {
    let mut cache = Cache::default();
    for run in runs {
        cache.runs.insert(run.id.as_str().to_owned(), run.clone());
    }
    cache
}

fn thread(id: &str) -> ThreadId {
    ThreadId::new(id).unwrap()
}

fn ids(runs: &[RunId]) -> Vec<&str> {
    runs.iter().map(RunId::as_str).collect()
}

fn entries(entries: &[Entry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.run.as_str()).collect()
}

fn thread_summary(id: &str, title: &str, lane_of: Option<&str>) -> ThreadSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "project": "p1", "title": title, "state": "idle",
        "lead_thread": lane_of, "lane": lane_of.is_some(),
        "revision": "1", "updated_at": "1",
    }))
    .unwrap()
}

fn lane(thread_id: &str, lead: &str, root: Option<&str>, generation: u64) -> LaneSummary {
    serde_json::from_value(serde_json::json!({
        "lane_id": format!("lane-{thread_id}"), "thread_id": thread_id, "lead_thread_id": lead,
        "policy": "attached", "management_revision": "1", "brief_revision": "1",
        "objective_preview": "objective", "root_run": root, "generation": generation.to_string(),
        "start": "started", "last_activity_at": "1", "revision": "1",
    }))
    .unwrap()
}

fn closed(mut summary: LaneSummary) -> LaneSummary {
    summary.current_close = Some(
        serde_json::from_value(serde_json::json!({"close_id": "close-1", "kind": "lead_closed"}))
            .unwrap(),
    );
    summary
}

/// What the lanes directory holds, by lane thread.
#[derive(Default)]
struct Directory {
    lanes: BTreeMap<ThreadId, LaneSummary>,
    unreadable: BTreeSet<ThreadId>,
    asked: BTreeSet<ThreadId>,
}

impl Directory {
    fn with(lanes: impl IntoIterator<Item = LaneSummary>) -> Self {
        Self {
            lanes: lanes
                .into_iter()
                .map(|lane| (lane.thread_id.clone(), lane))
                .collect(),
            ..Self::default()
        }
    }
}

impl LaneSource for Directory {
    fn state(&self, thread: &ThreadId, lead: &ThreadId) -> LaneState<'_> {
        match self.lanes.get(thread) {
            Some(lane)
                if lane.lead_thread_id.as_ref() == Some(lead)
                    && lane.policy != LaneManagementPolicy::Detached =>
            {
                LaneState::Managed(lane)
            }
            Some(_) => LaneState::NotManaged,
            None if self.unreadable.contains(thread) => LaneState::Unreadable,
            None => LaneState::Unknown,
        }
    }

    fn asked(&self, thread: &ThreadId) -> bool {
        self.asked.contains(thread)
    }
}

/// A panes view that was drawn in the frame before, so that it reads lanes.
fn drawn_panes() -> SubagentPanes {
    let mut panes = SubagentPanes::default();
    panes.mark_drawn();
    panes
}

/// A lead `t1` with one subagent of its own, and lanes of every kind:
/// - `l1`: working root `lr1` with a working subagent `lc1` and a finished one `lc1x`
/// - `l2`: root `lr2` that waits for its next input
/// - `l3`: root `lr3` that waits with no reason given
/// - `l4`: root `lr4` that works, but whose close stands
/// - `l5`: a lane of another lead, with a working root `lr5`
/// - `l6`: a lane whose root `lr6` is done
fn fixture() -> (Cache, Directory) {
    let mut cache = cache(&[
        run("run-1", "t1", None, "running"),
        run("run-1a", "t1", Some("run-1"), "running"),
        run("lr1", "l1", None, "running"),
        run("lc1", "l1", Some("lr1"), "running"),
        run("lc1x", "l1", Some("lr1"), "done"),
        waiting("lr2", "l2", Some("turn_completed")),
        waiting("lr3", "l3", None),
        run("lr4", "l4", None, "running"),
        run("lr5", "l5", None, "running"),
        run("lr6", "l6", None, "done"),
    ]);
    cache
        .threads
        .insert("t1".into(), thread_summary("t1", "Lead", None));
    for (id, lead) in [
        ("l1", "t1"),
        ("l2", "t1"),
        ("l3", "t1"),
        ("l4", "t1"),
        ("l5", "other"),
        ("l6", "t1"),
    ] {
        cache.threads.insert(
            id.into(),
            thread_summary(id, &format!("Lane {id}"), Some(lead)),
        );
    }
    let directory = Directory::with([
        lane("l1", "t1", Some("lr1"), 1),
        lane("l2", "t1", Some("lr2"), 1),
        lane("l3", "t1", Some("lr3"), 1),
        closed(lane("l4", "t1", Some("lr4"), 1)),
        lane("l5", "other", Some("lr5"), 1),
        lane("l6", "t1", Some("lr6"), 1),
    ]);
    (cache, directory)
}

fn sync(panes: &mut SubagentPanes, selected: &str, cache: &Cache, lanes: &Directory) -> Vec<RunId> {
    panes.sync(Some(&thread(selected)), cache, Some(lanes))
}

// Given: a thread with a root, its subagents (one waiting, one pending), a grandchild,
//        the children of an earlier root, the three ways a subagent ends, and another
//        thread's subagent
// When: the panes follow that thread
// Then: every run of it that has a parent is a pane or a finished candidate, however deep and
//       whichever root it hangs from; the roots and the other thread's run are neither;
//       finished ones are newest first
#[test]
fn every_subagent_of_the_thread_is_a_pane_or_a_candidate() {
    let cache = cache(&[
        run("run-1", "t1", None, "running"),
        run("run-1a", "t1", Some("run-1"), "waiting_for_user"),
        run("run-1b", "t1", Some("run-1"), "pending"),
        run("run-1c", "t1", Some("run-1b"), "waiting_for_approval"),
        run("run-0", "t1", None, "done"),
        run("run-0a", "t1", Some("run-0"), "running"),
        run("run-1d", "t1", Some("run-1"), "done"),
        run("run-1e", "t1", Some("run-1"), "failed"),
        run("run-1f", "t1", Some("run-1"), "cancelled"),
        run("run-2a", "t2", Some("run-2"), "running"),
    ]);
    let mut panes = SubagentPanes::default();
    panes.sync(Some(&thread("t1")), &cache, None);
    assert_eq!(
        entries(panes.running()),
        ["run-0a", "run-1a", "run-1b", "run-1c"]
    );
    assert_eq!(entries(panes.finished()), ["run-1f", "run-1e", "run-1d"]);

    panes.sync(None, &cache, None);
    assert!(panes.running().is_empty() && panes.finished().is_empty());
}

// Given: panes following t1 with two subagents running and one open finished one
// When: one running subagent ends, the open one works again, and then t2 is selected
// Then: the one that ended and was not open is released; the open one that works again
//       closes and stays held as a pane; selecting another thread releases the rest
#[test]
fn history_is_released_only_when_nothing_of_this_view_keeps_it() {
    let mut panes = SubagentPanes::default();
    let t1 = thread("t1");
    let mut cache = cache(&[
        run("run-1a", "t1", Some("run-1"), "running"),
        run("run-1b", "t1", Some("run-1"), "running"),
        run("run-1c", "t1", Some("run-1"), "done"),
    ]);
    assert!(panes.sync(Some(&t1), &cache, None).is_empty());
    panes.toggle(&RunId::new("run-1c").unwrap());
    panes.sync(Some(&t1), &cache, None);
    assert_eq!(panes.open().map(RunId::as_str), Some("run-1c"));
    for run in ["run-1a", "run-1b", "run-1c"] {
        assert!(panes.holds(&RunId::new(run).unwrap()), "{run}");
    }

    cache.runs.get_mut("run-1a").unwrap().phase = RunPhase::Done;
    cache.runs.get_mut("run-1c").unwrap().phase = RunPhase::Running;
    let released = panes.sync(Some(&t1), &cache, None);
    assert_eq!(ids(&released), ["run-1a"]);
    assert_eq!(panes.open(), None, "the open run works again, so it closes");
    assert!(panes.holds(&RunId::new("run-1c").unwrap()));

    let released = panes.sync(Some(&thread("t2")), &cache, None);
    assert_eq!(ids(&released), ["run-1b", "run-1c"]);
    assert!(!panes.holds(&RunId::new("run-1b").unwrap()));
}

// Given: panes with a running and a finished subagent of t1
// When: the finished one is picked twice, then one that is running
// Then: the first opens it and the second closes it; a run that is not a candidate opens
//       nothing
#[test]
fn picking_a_candidate_opens_it_and_picking_it_again_closes_it() {
    let mut panes = SubagentPanes::default();
    let cache = cache(&[
        run("run-1a", "t1", Some("run-1"), "running"),
        run("run-1b", "t1", Some("run-1"), "done"),
    ]);
    panes.sync(Some(&thread("t1")), &cache, None);
    let (running, finished) = (RunId::new("run-1a").unwrap(), RunId::new("run-1b").unwrap());
    panes.toggle(&finished);
    assert_eq!(panes.open(), Some(&finished));
    panes.toggle(&finished);
    assert_eq!(panes.open(), None);
    panes.toggle(&running);
    assert_eq!(panes.open(), None);
}

// Given: panes holding a running run of t1
// When: the tab is not drawn in a frame, then is
// Then: the history is wanted only in the frame it is drawn, with the thread that owns it: a
//       list the tab hides asks for nothing
#[test]
fn history_is_wanted_only_while_the_tab_is_drawn() {
    let mut panes = SubagentPanes::default();
    let cache = cache(&[run("run-1a", "t1", Some("run-1"), "running")]);
    panes.sync(Some(&thread("t1")), &cache, None);
    panes.begin_frame();
    assert_eq!(panes.wanted().count(), 0);
    panes.mark_drawn();
    let wanted: Vec<_> = panes.wanted().collect();
    assert_eq!(wanted.len(), 1);
    assert_eq!(wanted[0].0.as_str(), "t1");
    panes.begin_frame();
    assert_eq!(panes.wanted().count(), 0);
}

// Given: a lead with its own subagent and lanes that are working, waiting for input, waiting
//        with no reason, closed, another lead's and done
// When: the tab is on All, then This thread, then Lanes
// Then: All is the union; This thread has the lead's own subagent only; Lanes has the current
//       roots of the lanes that are open and its lead's, never a lane's subagent, and the
//       close and the other lead's lane hide their roots from every part
#[test]
fn the_filter_chooses_what_the_list_the_band_and_the_panes_show() {
    let (cache, directory) = fixture();
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(panes.scope(), Scope::All);
    assert_eq!(entries(panes.running()), ["lr1", "lr3", "run-1a"]);
    assert_eq!(entries(panes.finished()), ["lr6"]);
    let rows: Vec<_> = panes
        .list_view()
        .rows
        .iter()
        .map(|row| row.run.as_str())
        .collect();
    assert_eq!(rows, ["lr1", "lr2", "lr3", "lr6"]);
    assert!(panes.list_view().local && panes.list_view().lanes);

    panes.set_scope(Scope::ThisThread);
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(entries(panes.running()), ["run-1a"]);
    assert!(panes.finished().is_empty() && panes.list_view().rows.is_empty());

    panes.set_scope(Scope::Lanes);
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(entries(panes.running()), ["lr1", "lr3"]);
    assert_eq!(entries(panes.finished()), ["lr6"]);
    assert!(!panes.list_view().local && panes.list_view().lanes);
    assert!(panes.running().iter().all(|entry| entry.external));
    assert_eq!(
        panes.owner(&RunId::new("lr1").unwrap()).unwrap().as_str(),
        "l1"
    );
    assert_eq!(panes.title(&RunId::new("lr1").unwrap()), Some("Lane l1"));
}

// Given: a lane thread opened directly, one whose close stands among them
// When: the tab follows it under every filter
// Then: it shows that lane's subagents only, working in panes and ended in the band, whatever
//       the filter says and whether or not the lane is closed; its root, its lead and the
//       other lanes are not shown, and no run of it is marked as another thread's
#[test]
fn a_lane_thread_shows_its_own_subagents_whatever_the_filter_and_its_close() {
    let (cache, directory) = fixture();
    for scope in Scope::CHOICES {
        let mut panes = drawn_panes();
        panes.set_scope(scope);
        sync(&mut panes, "l1", &cache, &directory);
        assert_eq!(entries(panes.running()), ["lc1"], "{scope:?}");
        assert_eq!(entries(panes.finished()), ["lc1x"], "{scope:?}");
        assert!(!panes.list_view().filter && !panes.list_view().lanes);
        assert!(
            panes
                .running()
                .iter()
                .chain(panes.finished())
                .all(|entry| !entry.external && entry.thread.as_str() == "l1")
        );
    }

    let mut cache = cache;
    cache
        .runs
        .insert("lc4".into(), run("lc4", "l4", Some("lr4"), "running"));
    cache
        .runs
        .insert("lc4x".into(), run("lc4x", "l4", Some("lr4"), "done"));
    let mut panes = drawn_panes();
    sync(&mut panes, "l4", &cache, &directory);
    assert_eq!(entries(panes.running()), ["lc4"]);
    assert_eq!(entries(panes.finished()), ["lc4x"]);
}

// Given: a lane's root that runs, waits with no reason, waits for its next input, waits for
//        an answer, runs again and ends
// When: its phase and reason change under the lead's view
// Then: it is a pane, a pane, in the list only, in the list only, a pane and finished; a
//       change of the reason with the phase unchanged is followed
#[test]
fn a_lane_root_is_in_the_list_only_while_it_waits_for_the_person() {
    let mut run_of = run("lr1", "l1", None, "running");
    assert_eq!(lane_root_placement(&run_of), Placement::Pane);
    run_of = waiting("lr1", "l1", None);
    assert_eq!(lane_root_placement(&run_of), Placement::Pane);
    run_of = waiting("lr1", "l1", Some("turn_completed"));
    assert_eq!(lane_root_placement(&run_of), Placement::ListOnly);
    run_of = waiting("lr1", "l1", Some("blocking_questions"));
    assert_eq!(lane_root_placement(&run_of), Placement::ListOnly);
    run_of = run("lr1", "l1", None, "waiting_for_approval");
    assert_eq!(lane_root_placement(&run_of), Placement::Pane);
    run_of = run("lr1", "l1", None, "done");
    assert_eq!(lane_root_placement(&run_of), Placement::Finished);

    let (mut cache, directory) = fixture();
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert!(!entries(panes.running()).contains(&"lr2"));
    assert!(!entries(panes.finished()).contains(&"lr2"));
    assert!(
        panes
            .list_view()
            .rows
            .iter()
            .any(|row| row.run.as_str() == "lr2")
    );

    cache.runs.get_mut("lr2").unwrap().waiting_kind = None;
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.running()).contains(&"lr2"));

    cache.runs.insert(
        "lr2".into(),
        waiting("lr2", "l2", Some("blocking_questions")),
    );
    sync(&mut panes, "t1", &cache, &directory);
    assert!(!entries(panes.running()).contains(&"lr2"));

    cache
        .runs
        .insert("lr2".into(), run("lr2", "l2", None, "done"));
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.finished()).contains(&"lr2"));
}

// Given: the lead's view of a lane that the lead closes, and the close lifted again
// When: the directory entry changes under the tab
// Then: the root leaves the list, the band and the panes, and comes back with the state its run
//       has then
#[test]
fn a_close_hides_a_lane_root_until_it_is_lifted() {
    let (cache, mut directory) = fixture();
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.running()).contains(&"lr1"));

    let lifted = directory.lanes.get(&thread("l1")).unwrap().clone();
    directory.lanes.insert(thread("l1"), closed(lifted.clone()));
    let released = sync(&mut panes, "t1", &cache, &directory);
    assert!(!entries(panes.running()).contains(&"lr1"));
    assert!(
        panes
            .list_view()
            .rows
            .iter()
            .all(|row| row.run.as_str() != "lr1")
    );
    assert!(
        ids(&released).contains(&"lr1"),
        "its pane's history is let go"
    );

    directory.lanes.insert(thread("l1"), lifted);
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.running()).contains(&"lr1"));
}

// Given: lanes the directory has not read yet, one the core refused, and one read before
// When: the tab follows the lead
// Then: each unread lane is asked for once and counted as reading, the refused one is listed
//       as failed to retry, and the lane that was read is shown without waiting for them
#[test]
fn unread_lanes_are_asked_for_and_a_failed_one_is_kept_apart() {
    let (cache, mut directory) = fixture();
    directory.lanes.remove(&thread("l2"));
    directory.lanes.remove(&thread("l3"));
    directory.unreadable.insert(thread("l3"));
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    let view = panes.list_view();
    assert_eq!(view.reading, 1);
    assert_eq!(view.failed, [thread("l3")]);
    assert!(view.rows.iter().any(|row| row.run.as_str() == "lr1"));
    let intents = panes.take_intents();
    assert_eq!(intents.len(), 1);
    assert!(matches!(&intents[0], LaneIntent::Lookup { thread: t, .. } if t.as_str() == "l2"));

    directory.asked.insert(thread("l2"));
    sync(&mut panes, "t1", &cache, &directory);
    assert!(panes.take_intents().is_empty(), "an ask is not repeated");

    panes.retry_failed();
    let retries = panes.take_intents();
    assert!(
        matches!(&retries[..], [LaneIntent::Retry { thread: t, lead }]
        if t.as_str() == "l3" && lead.as_str() == "t1")
    );
}

// Given: a lane whose directory entry names the root `lr1`, and many old roots
// When: a root the entry does not name appears, and the tab is drawn again with it still there
// Then: the lead's lanes are asked to be read again once, not on every frame the old root
//       remains; roots already known at the first sight of a lane are not a change
#[test]
fn a_new_root_the_directory_does_not_name_reads_the_lane_again_once() {
    let (mut cache, directory) = fixture();
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert!(
        panes.take_intents().is_empty(),
        "single roots change nothing"
    );

    cache
        .runs
        .insert("lr1b".into(), run("lr1b", "l1", None, "running"));
    sync(&mut panes, "t1", &cache, &directory);
    let intents = panes.take_intents();
    assert!(
        matches!(&intents[..], [LaneIntent::Reread { thread: t, lead }]
        if t.as_str() == "l1" && lead.as_str() == "t1")
    );
    sync(&mut panes, "t1", &cache, &directory);
    assert!(panes.take_intents().is_empty());
}

// Given: a tab that was not drawn in the frame before
// When: the panes follow a lead whose lanes are not read
// Then: nothing is asked of the lanes and none is listed
#[test]
fn a_tab_that_was_not_drawn_reads_no_lanes() {
    let (cache, mut directory) = fixture();
    directory.lanes.remove(&thread("l2"));
    let mut panes = SubagentPanes::default();
    sync(&mut panes, "t1", &cache, &directory);
    assert!(panes.take_intents().is_empty());
    assert!(!panes.list_view().lanes && panes.list_view().rows.is_empty());
    assert_eq!(entries(panes.running()), ["run-1a"]);
}
