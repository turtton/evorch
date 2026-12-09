use std::collections::{BTreeMap, BTreeSet};

use super::scope::LaneSource;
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

fn waiting_child(id: &str, thread: &str, parent: &str, kind: &str) -> RunSummary {
    let mut summary = run(id, thread, Some(parent), "waiting_for_user");
    summary.waiting_kind = Some(serde_json::from_value(kind.into()).unwrap());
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

fn detached(mut summary: LaneSummary) -> LaneSummary {
    summary.policy = LaneManagementPolicy::Detached;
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

/// A lead `t1` with one subagent of its own, and lanes of every kind, each root with
/// subagents under it:
/// - `l1`: working root `lr1` with a working subagent `lc1` and a finished one `lc1x`; `lc1`
///   holds a working subagent `lc1g`, which holds a finished one `lc1gx`
/// - `l2`: root `lr2` that waits for its next input, with a working subagent `lc2`
/// - `l3`: root `lr3` that waits with no reason, with a subagent `lc3` that waits for its
///   next input; a run `lu3` whose parent is in no thread
/// - `l4`: root `lr4` that works with a working subagent `lc4`, but whose close stands
/// - `l5`: a lane of another lead, with a working root `lr5` and subagent `lc5`
/// - `l6`: a lane whose root `lr6` is done, with a finished subagent `lc6`
/// - `l7`: a lane that `t1` detached, with root `lr7` and a working subagent `lc7`
/// - `lx`: a run of `l2` whose parent is `lr1`, a root of another thread
fn fixture() -> (Cache, Directory) {
    let mut cache = cache(&[
        run("run-1", "t1", None, "running"),
        run("run-1a", "t1", Some("run-1"), "running"),
        run("lr1", "l1", None, "running"),
        run("lc1", "l1", Some("lr1"), "running"),
        run("lc1x", "l1", Some("lr1"), "done"),
        run("lc1g", "l1", Some("lc1"), "running"),
        run("lc1gx", "l1", Some("lc1g"), "done"),
        waiting("lr2", "l2", Some("turn_completed")),
        run("lc2", "l2", Some("lr2"), "running"),
        run("lx", "l2", Some("lr1"), "running"),
        waiting("lr3", "l3", None),
        waiting_child("lc3", "l3", "lr3", "turn_completed"),
        run("lu3", "l3", Some("ghost"), "running"),
        run("lr4", "l4", None, "running"),
        run("lc4", "l4", Some("lr4"), "running"),
        run("lr5", "l5", None, "running"),
        run("lc5", "l5", Some("lr5"), "running"),
        run("lr6", "l6", None, "done"),
        run("lc6", "l6", Some("lr6"), "done"),
        run("lr7", "l7", None, "running"),
        run("lc7", "l7", Some("lr7"), "running"),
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
        ("l7", "t1"),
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
        detached(lane("l7", "t1", Some("lr7"), 1)),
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
//        with no reason, closed, another lead's, done and detached, every root with subagents
// When: the tab is on All, then This thread, then Lanes
// Then: All is the union; This thread has the lead's own subagent only; Lanes has the
//       subagents of the open lanes of the lead at every depth, never a root, and the close,
//       the other lead's lane and the detach hide theirs from every part; the runs of another
//       thread's edge and of no known parent are in none
#[test]
fn the_filter_chooses_what_the_list_the_band_and_the_panes_show() {
    let (cache, directory) = fixture();
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(panes.scope(), Scope::All);
    assert_eq!(
        entries(panes.running()),
        ["lc1", "lc1g", "lc2", "lc3", "run-1a"]
    );
    assert_eq!(entries(panes.finished()), ["lc1gx", "lc1x", "lc6"]);
    let rows: Vec<_> = panes
        .list_view()
        .rows
        .iter()
        .map(|row| row.run.as_str())
        .collect();
    assert_eq!(rows, ["lc1gx", "lc1x", "lc1g", "lc6", "lc3", "lc2", "lc1"]);
    assert!(panes.list_view().local && panes.list_view().lanes);

    panes.set_scope(Scope::ThisThread);
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(entries(panes.running()), ["run-1a"]);
    assert!(panes.finished().is_empty() && panes.list_view().rows.is_empty());

    panes.set_scope(Scope::Lanes);
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(entries(panes.running()), ["lc1", "lc1g", "lc2", "lc3"]);
    assert_eq!(entries(panes.finished()), ["lc1gx", "lc1x", "lc6"]);
    assert!(!panes.list_view().local && panes.list_view().lanes);
    assert!(
        panes
            .running()
            .iter()
            .chain(panes.finished())
            .all(|entry| entry.external())
    );
    for (run, owner) in [
        ("lc1", "l1"),
        ("lc1g", "l1"),
        ("lc1gx", "l1"),
        ("lc6", "l6"),
    ] {
        assert_eq!(
            panes.owner(&RunId::new(run).unwrap()).unwrap().as_str(),
            owner,
            "{run} is read through the lane thread that owns it"
        );
    }
    let lane_of = |run: &str| {
        panes
            .list_view()
            .rows
            .iter()
            .find(|row| row.run.as_str() == run)
            .map(|row| (row.thread.as_str(), row.lane.as_str()))
    };
    assert_eq!(lane_of("lc1g"), Some(("l1", "Lane l1")));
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
        assert_eq!(entries(panes.running()), ["lc1", "lc1g"], "{scope:?}");
        assert_eq!(entries(panes.finished()), ["lc1gx", "lc1x"], "{scope:?}");
        assert!(!panes.list_view().filter && !panes.list_view().lanes);
        assert!(
            panes
                .running()
                .iter()
                .chain(panes.finished())
                .all(|entry| !entry.external() && entry.thread.as_str() == "l1")
        );
    }

    let mut panes = drawn_panes();
    sync(&mut panes, "l4", &cache, &directory);
    assert_eq!(entries(panes.running()), ["lc4"]);
}

// Given: a lane's subagents under a root that runs, waits with no reason, waits for its next
//        input, waits for an answer and ends
// When: the root's phase and reason change under the lead's view
// Then: the subagents stay panes whatever the root waits for, and stay as they are when the
//       root ends: each is placed by its own phase, and the root is never shown
#[test]
fn a_subagent_is_placed_by_its_own_phase_not_its_roots_wait() {
    let (mut cache, directory) = fixture();
    let mut panes = drawn_panes();
    for (phase, kind) in [
        ("running", None),
        ("waiting_for_user", None),
        ("waiting_for_user", Some("turn_completed")),
        ("waiting_for_user", Some("blocking_questions")),
        ("waiting_for_approval", None),
        ("done", None),
    ] {
        let mut root = run("lr1", "l1", None, phase);
        root.waiting_kind = kind.map(|kind| serde_json::from_value(kind.into()).unwrap());
        cache.runs.insert("lr1".into(), root);
        sync(&mut panes, "t1", &cache, &directory);
        assert!(
            entries(panes.running()).contains(&"lc1"),
            "{phase} {kind:?}: the working subagent stays a pane"
        );
        assert!(entries(panes.finished()).contains(&"lc1x"));
        assert!(
            !entries(panes.running())
                .iter()
                .chain(&entries(panes.finished()))
                .any(|run| *run == "lr1"),
            "{phase} {kind:?}: the root is not shown"
        );
    }

    // `lc3` waits for its next input under a root that waits with no reason: a pane, as its own
    // phase says.
    assert!(entries(panes.running()).contains(&"lc3"));

    cache
        .runs
        .insert("lc1".into(), run("lc1", "l1", Some("lr1"), "done"));
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.finished()).contains(&"lc1"));
    assert!(!entries(panes.running()).contains(&"lc1"));
    assert!(
        entries(panes.running()).contains(&"lc1g"),
        "a grandchild is placed by its own phase, not its parent's"
    );
}

// Given: the lead's view of a lane that the lead closes, and the close lifted again
// When: the directory entry changes under the tab
// Then: the lane's subagents leave the list, the band and the panes, and come back with the
//       state their runs have then
#[test]
fn a_close_hides_a_lanes_subagents_until_it_is_lifted() {
    let (cache, mut directory) = fixture();
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.running()).contains(&"lc1"));

    let lifted = directory.lanes.get(&thread("l1")).unwrap().clone();
    directory.lanes.insert(thread("l1"), closed(lifted.clone()));
    let released = sync(&mut panes, "t1", &cache, &directory);
    for run in ["lc1", "lc1g"] {
        assert!(!entries(panes.running()).contains(&run));
        assert!(
            ids(&released).contains(&run),
            "{run}: its pane's history is let go"
        );
    }
    assert!(
        panes
            .list_view()
            .rows
            .iter()
            .all(|row| row.thread.as_str() != "l1")
    );
    assert!(!entries(panes.finished()).contains(&"lc1x"));

    directory.lanes.insert(thread("l1"), lifted);
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.running()).contains(&"lc1g"));
    assert!(entries(panes.finished()).contains(&"lc1x"));
}

// Given: a lane whose root the directory names `lr1`, and the lane read again after it changed
//        its root to `lr1b`, which holds subagents of its own
// When: the directory names the new root
// Then: the subagents of the old root, which the cache still holds, are in no part, and those
//       of the new root are; a root the projection does not hold for that lane shows nothing
//       until it does
#[test]
fn only_the_current_roots_subagents_are_shown() {
    let (mut cache, mut directory) = fixture();
    cache
        .runs
        .insert("lr1b".into(), run("lr1b", "l1", None, "running"));
    cache
        .runs
        .insert("lc1b".into(), run("lc1b", "l1", Some("lr1b"), "running"));
    let mut panes = drawn_panes();
    directory
        .lanes
        .insert(thread("l1"), lane("l1", "t1", Some("lr1b"), 2));
    sync(&mut panes, "t1", &cache, &directory);
    assert!(entries(panes.running()).contains(&"lc1b"));
    for old in ["lc1", "lc1g"] {
        assert!(!entries(panes.running()).contains(&old), "{old}");
    }
    assert!(!entries(panes.finished()).contains(&"lc1x"));
    assert!(!entries(panes.finished()).contains(&"lc1gx"));

    // The directory names a root the projection does not hold yet: nothing is guessed.
    directory
        .lanes
        .insert(thread("l1"), lane("l1", "t1", Some("lr1c"), 3));
    sync(&mut panes, "t1", &cache, &directory);
    assert!(
        panes
            .list_view()
            .rows
            .iter()
            .all(|row| row.thread.as_str() != "l1")
    );
    assert!(!entries(panes.running()).contains(&"lc1b"));
}

// Given: a root that the directory names, which the projection holds with a parent
// When: the tab follows the lead
// Then: nothing under it is shown: a root is confirmed as the lane thread's parentless run
//       before anything is read under it
#[test]
fn a_root_that_is_not_parentless_in_its_lane_shows_nothing_under_it() {
    let (mut cache, directory) = fixture();
    cache
        .runs
        .insert("lr6".into(), run("lr6", "l6", Some("elsewhere"), "done"));
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert!(!entries(panes.finished()).contains(&"lc6"));

    let (mut cache, directory) = fixture();
    cache
        .runs
        .insert("lr6".into(), run("lr6", "other", None, "done"));
    sync(&mut panes, "t1", &cache, &directory);
    assert!(!entries(panes.finished()).contains(&"lc6"));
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
    assert!(view.rows.iter().any(|row| row.run.as_str() == "lc1"));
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

// Given: a lead with its own subagent, lanes with subagents, and a lane whose title is empty
// When: the tab is on All
// Then: a lane's run carries where its lane thread is and its title (its id while the title is
//       empty), and the lead's own run carries none
#[test]
fn a_lane_runs_entry_names_the_lane_thread_to_open() {
    let (mut cache, directory) = fixture();
    cache
        .threads
        .insert("l2".into(), thread_summary("l2", "", Some("t1")));
    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    let lane_of = |run: &str| {
        panes
            .running()
            .iter()
            .find(|entry| entry.run.as_str() == run)
            .unwrap_or_else(|| panic!("{run} is a pane"))
            .lane
            .clone()
    };
    let named = lane_of("lc1").expect("a lane's run has a lane");
    assert_eq!(
        (named.project.as_str(), named.title.as_str()),
        ("p1", "Lane l1")
    );
    assert_eq!(lane_of("lc2").map(|lane| lane.title), Some("l2".to_owned()));
    assert_eq!(lane_of("run-1a"), None);
}

/// A run id of the time-ordered form, whose last digit `c` stands for when it was created.
fn rid(c: char) -> String {
    format!("run-01k{}{c}", "0".repeat(22))
}

// Given: a lead with two open lanes whose thread ids sort opposite to the age of their runs,
//        and subagents created alternately: lane b, lane a, the lead, lane b (a grandchild),
//        lane a (a grandchild), the lead; some of them working, some finished
// When: the tab is on All, This thread and Lanes
// Then: the list and the finished runs are newest first whichever lane or thread a run is in,
//       and the working panes keep their run id order, oldest first
#[test]
fn lists_are_newest_first_across_lanes_and_the_lead_while_the_panes_keep_their_order() {
    let (b, c, d, e, f, g) = (rid('b'), rid('c'), rid('d'), rid('e'), rid('f'), rid('g'));
    let mut cache = cache(&[
        run("run-1", "t1", None, "running"),
        run(&d, "t1", Some("run-1"), "running"),
        run(&g, "t1", Some("run-1"), "done"),
        run("lra", "la", None, "running"),
        run(&c, "la", Some("lra"), "done"),
        run(&f, "la", Some(&c), "running"),
        run("lrb", "lb", None, "running"),
        run(&b, "lb", Some("lrb"), "running"),
        run(&e, "lb", Some(&b), "done"),
    ]);
    cache
        .threads
        .insert("t1".into(), thread_summary("t1", "Lead", None));
    for id in ["la", "lb"] {
        cache.threads.insert(
            id.into(),
            thread_summary(id, &format!("Lane {id}"), Some("t1")),
        );
    }
    let directory = Directory::with([
        lane("la", "t1", Some("lra"), 1),
        lane("lb", "t1", Some("lrb"), 1),
    ]);
    let rows = |panes: &SubagentPanes| -> Vec<String> {
        panes
            .list_view()
            .rows
            .iter()
            .map(|row| row.run.as_str().to_owned())
            .collect()
    };
    let owned = |ids: Vec<&str>| ids.into_iter().map(str::to_owned).collect::<Vec<_>>();
    let entries = |list: &[Entry]| owned(self::entries(list));
    let literal = |chars: &str| -> Vec<String> { chars.chars().map(rid).collect() };

    let mut panes = drawn_panes();
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(rows(&panes), literal("fecb"));
    assert_eq!(entries(panes.finished()), literal("gec"));
    assert_eq!(entries(panes.running()), literal("bdf"));

    panes.set_scope(Scope::ThisThread);
    sync(&mut panes, "t1", &cache, &directory);
    assert!(rows(&panes).is_empty());
    assert_eq!(entries(panes.finished()), literal("g"));
    assert_eq!(entries(panes.running()), literal("d"));

    panes.set_scope(Scope::Lanes);
    sync(&mut panes, "t1", &cache, &directory);
    assert_eq!(rows(&panes), literal("fecb"));
    assert_eq!(entries(panes.finished()), literal("ec"));
    assert_eq!(entries(panes.running()), literal("bf"));
}
