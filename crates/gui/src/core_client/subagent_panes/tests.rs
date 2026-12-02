use super::*;
use workbench_protocol::views::RunSummary;

fn run(id: &str, thread: &str, parent: Option<&str>, phase: &str) -> RunSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "thread": thread, "parent_run": parent, "role": "worker",
        "phase": phase, "revision": "1",
    }))
    .unwrap()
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
    panes.sync(Some(&thread("t1")), &cache);
    assert_eq!(
        ids(panes.running()),
        ["run-0a", "run-1a", "run-1b", "run-1c"]
    );
    assert_eq!(ids(panes.finished()), ["run-1f", "run-1e", "run-1d"]);

    panes.sync(None, &cache);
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
    assert!(panes.sync(Some(&t1), &cache).is_empty());
    panes.toggle(&RunId::new("run-1c").unwrap());
    panes.sync(Some(&t1), &cache);
    assert_eq!(panes.open().map(RunId::as_str), Some("run-1c"));
    for run in ["run-1a", "run-1b", "run-1c"] {
        assert!(panes.holds(&RunId::new(run).unwrap()), "{run}");
    }

    cache.runs.get_mut("run-1a").unwrap().phase = RunPhase::Done;
    cache.runs.get_mut("run-1c").unwrap().phase = RunPhase::Running;
    let released = panes.sync(Some(&t1), &cache);
    assert_eq!(ids(&released), ["run-1a"]);
    assert_eq!(panes.open(), None, "the open run works again, so it closes");
    assert!(panes.holds(&RunId::new("run-1c").unwrap()));

    let released = panes.sync(Some(&thread("t2")), &cache);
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
    panes.sync(Some(&thread("t1")), &cache);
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
// Then: the history is wanted only in the frame it is drawn: a list the tab hides asks for
//       nothing
#[test]
fn history_is_wanted_only_while_the_tab_is_drawn() {
    let mut panes = SubagentPanes::default();
    let cache = cache(&[run("run-1a", "t1", Some("run-1"), "running")]);
    panes.sync(Some(&thread("t1")), &cache);
    panes.begin_frame();
    assert_eq!(panes.wanted().count(), 0);
    panes.mark_drawn();
    assert_eq!(panes.wanted().count(), 1);
    panes.begin_frame();
    assert_eq!(panes.wanted().count(), 0);
}
