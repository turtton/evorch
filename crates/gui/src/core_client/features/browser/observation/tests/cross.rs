//! The page of a lane's run, watched from a pane of the Subagents tab. The run belongs to
//! another thread than the one the tab is on: it is watched through the one watch, its own
//! thread's list is read once when the run is chosen, and nothing of the selected thread's
//! list, period or answers touches it.
use super::*;

fn id(run: &str) -> RunId {
    RunId::new(run).unwrap()
}

fn panes(rig: &mut Rig, watching: &[&str]) {
    rig.harness.state_mut().band = Some(watching.iter().map(|run| id(run)).collect());
    rig.pump();
}

fn first_frame(rig: &mut Rig, sequence: u64) {
    let scope = rig.live_scope();
    rig.publish(rig.live_tag(), frame(&scope, 1, sequence));
    rig.pump();
}

fn view<'a>(rig: &'a Rig, run: &str) -> PaneView<'a> {
    rig.state().feature.band_view(&id(run))
}

fn availability(rig: &Rig, run: &str) -> Availability {
    rig.state().feature.band_availability(&id(run))
}

fn lane_scope(run: &str) -> ObservationScope {
    scope_in("lane", run, "i1")
}

fn choose_in(rig: &mut Rig, thread: &str, run: &str) {
    rig.feature().band_observe(target_in(thread, run));
    rig.pump();
}

fn lists_of(rig: &Rig, thread: &str) -> usize {
    rig.core
        .queries
        .iter()
        .filter(|q| {
            matches!(q, Query::Browser(BrowserQuery::ListAgentRuns { thread: t, .. })
                if t.as_str() == thread)
        })
        .count()
}

fn lane_page<'a>(rig: &'a Rig, run: &str) -> LanePage<'a> {
    rig.state().feature.band_lane_page(&id(run))
}

fn unsubscribes(rig: &Rig) -> usize {
    rig.core
        .commands
        .iter()
        .filter(|c| unsubscribed(c).is_some())
        .count()
}

/// A tab on thread `t` listing `run-a`, and thread `lane` with `run-l` and `run-m`; the
/// panes show all three runs' pages.
fn lane_rig(visible_tab: bool) -> Rig {
    let mut rig = if visible_tab {
        Rig::new(&["run-a"])
    } else {
        Rig::without_tab(&["run-a"])
    };
    rig.core.by_thread = true;
    rig.core
        .scopes
        .extend([lane_scope("run-l"), lane_scope("run-m")]);
    panes(&mut rig, &["run-a", "run-l", "run-m"]);
    rig
}

fn assert_one_watch(rig: &Rig, run: &str) {
    assert!(
        rig.core.subscriptions.len() <= 1,
        "one subscription at a time: {:?}",
        rig.core.subscriptions
    );
    assert_eq!(
        rig.state()
            .feature
            .live
            .as_ref()
            .map(|l| l.scope.run.clone()),
        Some(id(run))
    );
    assert_eq!(rig.state().inbox.usage().0, 1, "one data slot");
}

// Given: a pane of the lead's thread and the lane's run listed by the lane's thread only
// When: the person chooses the lane's page in its pane, with the Browser tab shown too
// Then: the lane thread's list is read once, its page is subscribed and shown live, and the
//       selection is not moved to the lane's thread
#[test]
fn a_lane_page_is_watched_where_it_is_and_the_selection_stays() {
    let mut rig = lane_rig(true);
    assert_eq!(
        lists_of(&rig, "lane"),
        0,
        "no lane is read before it is chosen"
    );
    choose_in(&mut rig, "lane", "run-l");
    assert_eq!(lists_of(&rig, "lane"), 1);
    assert_eq!(
        lists_of(&rig, "t"),
        1,
        "the lead's list is not read again for it"
    );
    assert_eq!(
        subscribe_of(rig.core.commands.last().unwrap()),
        Some(&lane_scope("run-l"))
    );
    first_frame(&mut rig, 1);
    assert!(view(&rig, "run-l").live && view(&rig, "run-l").texture.is_some());
    assert_eq!(lane_page(&rig, "run-l"), LanePage::Present);
    assert!(
        rig.core.navigations.is_empty(),
        "the lead's selection is not moved: {:?}",
        rig.core.navigations
    );
    assert_eq!(
        rig.state().selection.thread.as_ref().map(|t| t.as_str()),
        Some("t")
    );
}

// Given: a lane's page streaming in a pane
// When: the lead thread's list is due, and is answered with the lead's runs only, then with
//       none, then refused
// Then: each time the list is asked for and its answer is taken in, while the lane's watch is
//       not verified, not released and keeps taking frames
#[test]
fn the_lead_threads_period_completes_while_a_lane_page_is_watched() {
    let mut rig = lane_rig(false);
    choose_in(&mut rig, "lane", "run-l");
    first_frame(&mut rig, 1);
    let subscription = rig.subscription();
    let (snapshots, commands, cancels) = (
        rig.core.snapshots(),
        rig.core.commands.len(),
        rig.core.cancels.len(),
    );
    let lane_lists = lists_of(&rig, "lane");

    // The lead's list names `run-a` and not the lane's run.
    let before = lists_of(&rig, "t");
    rig.advance(RELIST_PERIOD);
    assert_eq!(lists_of(&rig, "t"), before + 1, "the list was asked for");
    assert_eq!(
        rig.state().feature.relist_in(rig.now()),
        Some(RELIST_PERIOD),
        "its answer was taken in and the next one is waited for"
    );
    assert_eq!(availability(&rig, "run-a"), Availability::Available);
    assert_eq!(availability(&rig, "run-l"), Availability::Unavailable);

    // Not even `run-a` is listed any more.
    rig.core.scopes.retain(|s| s.thread.as_str() != "t");
    rig.advance(RELIST_PERIOD);
    assert_eq!(lists_of(&rig, "t"), before + 2);
    assert_eq!(availability(&rig, "run-a"), Availability::Unavailable);
    assert_eq!(
        rig.state().feature.relist_in(rig.now()),
        Some(RELIST_PERIOD)
    );

    // A refused list.
    rig.core.fail_list = true;
    rig.advance(RELIST_PERIOD);
    assert_eq!(lists_of(&rig, "t"), before + 3);
    assert!(
        rig.state().feature.list_error.is_some(),
        "the refusal was taken in"
    );

    assert_eq!(
        rig.core.snapshots(),
        snapshots,
        "the watch was not verified"
    );
    assert_eq!(
        rig.core.commands.len(),
        commands,
        "nothing was subscribed or released"
    );
    assert_eq!(rig.core.cancels.len(), cancels, "its data slot stays");
    assert_eq!(
        lists_of(&rig, "lane"),
        lane_lists,
        "the lane's list is not read on a period"
    );
    assert_eq!(rig.subscription(), subscription);
    rig.publish(rig.live_tag(), frame(&rig.live_scope(), 1, 2));
    rig.pump();
    assert!(view(&rig, "run-l").live && view(&rig, "run-l").texture.is_some());
    assert_one_watch(&rig, "run-l");
}

// Given: the Browser tab shown, a lead run watched, and the lane's runs chosen one after the
//        other in their panes, and the tab's own choice last
// When: each choice is made
// Then: the previous subscription and data slot are released and there is one watch only, in
//       the tab and the panes together
#[test]
fn the_tab_and_the_lane_panes_hold_one_watch_between_them() {
    let mut rig = lane_rig(true);
    choose_in(&mut rig, "t", "run-a");
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-a");
    let released = unsubscribes(&rig);

    choose_in(&mut rig, "lane", "run-l");
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-l");
    assert_eq!(
        unsubscribes(&rig),
        released + 1,
        "A's subscription was released"
    );
    assert_eq!(rig.core.cancels.len(), 1, "A's data slot was given back");

    choose_in(&mut rig, "lane", "run-m");
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-m");
    assert_eq!(unsubscribes(&rig), released + 2);
    assert_eq!(rig.core.cancels.len(), 2);

    rig.click("run-a");
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-a");
    assert_eq!(unsubscribes(&rig), released + 3);
    assert_eq!(rig.core.cancels.len(), 3);
    assert_eq!(rig.core.subscribes(), 4);
    assert!(rig.core.navigations.is_empty());
}

// Given: a lane run whose thread lists no page for it, and one whose list is refused
// When: they are chosen, a long time passes, and the refused one is chosen again
// Then: "no page" and "failed" are told apart, nothing is subscribed or read again by itself,
//       and the choice again reads it and watches it
#[test]
fn no_page_and_a_failed_list_are_told_apart_and_nothing_is_read_again_by_itself() {
    let mut rig = lane_rig(false);
    panes(&mut rig, &["run-a", "run-l", "run-gone"]);
    choose_in(&mut rig, "lane", "run-gone");
    assert_eq!(lane_page(&rig, "run-gone"), LanePage::Absent);
    assert_eq!(rig.core.subscribes(), 0);
    assert!(rig.state().feature.live.is_none());

    rig.core.fail_list = true;
    choose_in(&mut rig, "lane", "run-l");
    assert_eq!(lane_page(&rig, "run-l"), LanePage::Failed("list refused"));
    assert_eq!(rig.core.subscribes(), 0);
    assert_eq!(lane_page(&rig, "run-gone"), LanePage::Unasked);

    rig.core.fail_list = false;
    let lane_lists = lists_of(&rig, "lane");
    for _ in 0..4 {
        rig.advance(RELIST_PERIOD);
    }
    assert_eq!(lists_of(&rig, "lane"), lane_lists, "no period for a lane");
    assert_eq!(rig.core.subscribes(), 0);

    choose_in(&mut rig, "lane", "run-l");
    assert_eq!(lists_of(&rig, "lane"), lane_lists + 1);
    assert_eq!(lane_page(&rig, "run-l"), LanePage::Present);
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-l");
}

// Given: a lane's page watched in its pane
// When: the pane stops showing it and shows it again, and then the thread is changed
// Then: the watch is given back and the lane's list is read again for the second showing;
//       a change of thread leaves no lane choice behind
#[test]
fn a_lane_watch_goes_with_its_pane_and_with_the_selection() {
    let mut rig = lane_rig(false);
    choose_in(&mut rig, "lane", "run-l");
    first_frame(&mut rig, 1);
    let tag = rig.live_tag();

    panes(&mut rig, &["run-a"]);
    assert!(rig.state().feature.live.is_none());
    assert_eq!(rig.core.cancels, [tag]);
    assert!(rig.core.subscriptions.is_empty());
    assert_eq!(rig.state().inbox.usage().0, 0);
    assert_eq!(lists_of(&rig, "lane"), 1);

    panes(&mut rig, &["run-a", "run-l"]);
    assert_eq!(lists_of(&rig, "lane"), 2, "shown again: asked afresh");
    assert_eq!(rig.core.subscribes(), 2);
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-l");

    rig.select("t2");
    assert!(rig.state().feature.live.is_none());
    assert!(rig.core.subscriptions.is_empty());
    assert!(!rig.state().feature.band_is_target(&id("run-l")));
    assert_eq!(lane_page(&rig, "run-l"), LanePage::Unasked);
}

// Given: a lane's page watched, and the core says its page was revoked
// When: the person chooses it again
// Then: it is read and watched again (the hold of the old watch does not stop a new choice)
#[test]
fn a_lane_page_that_ended_is_watched_again_when_chosen_again() {
    let mut rig = lane_rig(false);
    choose_in(&mut rig, "lane", "run-l");
    first_frame(&mut rig, 1);
    rig.core.revoked.push(lane_scope("run-l"));
    rig.event(ObservationState::Revoked);
    assert!(rig.state().feature.live.is_none());
    assert!(view(&rig, "run-l").note.is_some(), "why it ended is said");

    rig.core.revoked.clear();
    choose_in(&mut rig, "lane", "run-l");
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-l");
}

// Given: a lead run shown in the Browser and kept as a still, then a lane's page watched in
//        its pane, whose verification the core would refuse
// When: the lead's run closes its last page and the lead's period list comes due
// Then: the list completes and only the lead's own still is put to the core (revoked, so it
//       goes); nothing is asked about the lane's page, it is not released, and it takes frames
//       on the same subscription
#[test]
fn a_lead_run_revoked_by_the_period_does_not_put_the_lane_watch_to_the_core() {
    let mut rig = lane_rig(false);
    choose_in(&mut rig, "t", "run-a");
    first_frame(&mut rig, 1);
    choose_in(&mut rig, "lane", "run-l");
    first_frame(&mut rig, 1);
    assert!(view(&rig, "run-a").texture.is_some() && !view(&rig, "run-a").live);
    let subscription = rig.subscription();
    rig.core.denied.push(lane_scope("run-l"));
    rig.core.revoked.push(scope("run-a"));
    rig.core.scopes.retain(|s| s.run.as_str() != "run-a");
    let (asked, commands, cancels) = (
        rig.core.queries.len(),
        rig.core.commands.len(),
        rig.core.cancels.len(),
    );
    let lead_lists = lists_of(&rig, "t");

    rig.advance(RELIST_PERIOD);

    assert_eq!(
        lists_of(&rig, "t"),
        lead_lists + 1,
        "the list was asked for"
    );
    assert_eq!(
        rig.state().feature.relist_in(rig.now()),
        Some(RELIST_PERIOD),
        "its answer was taken in"
    );
    let new: Vec<_> = rig.core.queries[asked..].to_vec();
    let checked: Vec<_> = new
        .iter()
        .filter_map(|q| match q {
            Query::Browser(BrowserQuery::GetAgentObservation { scope }) => Some(scope.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        checked,
        [scope("run-a")],
        "only the lead's own page: {new:?}"
    );
    assert!(
        view(&rig, "run-a").texture.is_none(),
        "the revoked still went"
    );
    assert_eq!(
        rig.core.commands.len(),
        commands,
        "nothing released or subscribed"
    );
    assert_eq!(rig.core.cancels.len(), cancels);
    assert_eq!(rig.subscription(), subscription);
    rig.publish(rig.live_tag(), frame(&rig.live_scope(), 1, 2));
    rig.pump();
    assert!(view(&rig, "run-l").live && view(&rig, "run-l").texture.is_some());
    assert_one_watch(&rig, "run-l");
}

// Given: a subscribe for the lead's run asked and not yet answered
// When: the person chooses the lane's page, and then the old answer arrives
// Then: the new subscription is not asked before the old one is released, so the core never
//       holds two
#[test]
fn a_switch_waits_for_the_old_subscribe_to_answer_and_be_released() {
    let mut rig = lane_rig(false);
    rig.feature().band_observe(target_in("t", "run-a"));
    rig.harness.run_steps(2);
    let held = {
        let frame = &mut rig.harness.state_mut().frame;
        let at = frame
            .actions
            .iter()
            .position(
                |a| matches!(&a.request, FeatureRequest::Command(c) if subscribe_of(c).is_some()),
            )
            .expect("the subscribe of run-a");
        frame.actions.remove(at)
    };
    rig.pump();
    choose_in(&mut rig, "lane", "run-l");
    assert_eq!(
        rig.core.subscribes(),
        0,
        "nothing was asked while A's answer is out"
    );
    assert!(rig.core.subscriptions.is_empty());

    rig.answer(held);
    rig.pump();
    let mut open = 0_i32;
    let mut most = 0_i32;
    for command in &rig.core.commands {
        if subscribe_of(command).is_some() {
            open += 1;
        } else if unsubscribed(command).is_some() {
            open -= 1;
        }
        most = most.max(open);
    }
    assert_eq!(most, 1, "never two at once: {:?}", rig.core.commands);
    assert_eq!(rig.core.subscribes(), 2);
    first_frame(&mut rig, 1);
    assert_one_watch(&rig, "run-l");
}
