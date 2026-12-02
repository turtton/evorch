//! The panes of the Subagents tab on the one observation: they list, they show a run's page
//! and let it go, and the watch stays the one the person chose last. The Browser tab is not
//! shown unless a test says so.
use super::*;

fn id(run: &str) -> RunId {
    RunId::new(run).unwrap()
}

/// The Subagents tab is drawn with panes; `watching` of them show their run's page.
fn panes(rig: &mut Rig, watching: &[&str]) {
    rig.harness.state_mut().band = Some(watching.iter().map(|run| id(run)).collect());
    rig.pump();
}

/// The person chose to watch `run` from a pane.
fn choose(rig: &mut Rig, run: &str) {
    rig.feature().band_observe(target(run));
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

// Given: a Subagents tab drawn with panes while the Browser tab is not shown
// When: nothing is chosen, then a page is chosen
// Then: the runs are listed once and nothing is subscribed until a pane's page is chosen
#[test]
fn panes_list_the_runs_and_subscribe_only_to_the_chosen_page() {
    let mut rig = Rig::without_tab(&["run-a", "run-b"]);
    assert_eq!(
        rig.core.lists(),
        0,
        "nothing is asked while no surface is drawn"
    );
    assert_eq!(availability(&rig, "run-a"), Availability::Unknown);

    panes(&mut rig, &[]);
    assert_eq!(rig.core.lists(), 1);
    assert_eq!(availability(&rig, "run-a"), Availability::Available);
    assert_eq!(availability(&rig, "run-c"), Availability::Unavailable);
    assert_eq!(rig.core.subscribes(), 0, "a list is not a watch");

    panes(&mut rig, &["run-a", "run-b"]);
    assert_eq!(
        rig.core.subscribes(),
        0,
        "a pane showing a page does not choose it"
    );

    choose(&mut rig, "run-a");
    assert_eq!(rig.core.subscribes(), 1);
    assert_eq!(
        subscribe_of(rig.core.commands.last().unwrap()),
        Some(&scope("run-a"))
    );
    first_frame(&mut rig, 1);
    assert!(view(&rig, "run-a").live);
    assert!(view(&rig, "run-a").texture.is_some());
    assert!(view(&rig, "run-b").texture.is_none());
    assert_eq!(
        rig.core.lists(),
        1,
        "the list is not asked again for a pane"
    );
}

// Given: two panes with a page each, A watched and shown
// When: B is chosen, time passes, and A is chosen again
// Then: A keeps its last picture as a still one with its age while B is watched; on the way
//       back A's still is not shown as live until its first new frame, and B's still stays
#[test]
fn the_other_pane_keeps_its_last_picture_with_its_age_and_is_not_live_until_a_new_frame() {
    let mut rig = Rig::without_tab(&["run-a", "run-b"]);
    panes(&mut rig, &["run-a", "run-b"]);
    choose(&mut rig, "run-a");
    first_frame(&mut rig, 1);
    rig.advance(Duration::from_secs(5));
    assert!(view(&rig, "run-a").live);
    assert_eq!(view(&rig, "run-a").age, None, "a live picture has no age");

    choose(&mut rig, "run-b");
    assert_eq!(rig.core.subscribes(), 2);
    assert!(rig.core.commands.iter().any(|c| unsubscribed(c).is_some()));
    let still = view(&rig, "run-a");
    assert!(!still.live && still.texture.is_some());
    assert_eq!(still.age, Some(Duration::from_secs(5)));
    assert!(view(&rig, "run-b").waiting, "B has no frame yet");
    assert!(view(&rig, "run-b").texture.is_none());

    rig.advance(Duration::from_secs(7));
    assert_eq!(view(&rig, "run-a").age, Some(Duration::from_secs(12)));
    first_frame(&mut rig, 1);
    assert!(view(&rig, "run-b").live);

    choose(&mut rig, "run-a");
    let back = view(&rig, "run-a");
    assert!(!back.live, "the old picture is not live before a new frame");
    assert!(back.waiting && back.texture.is_some());
    assert!(view(&rig, "run-b").texture.is_some() && !view(&rig, "run-b").live);
    first_frame(&mut rig, 1);
    assert!(view(&rig, "run-a").live);
    assert_eq!(view(&rig, "run-a").age, None);
}

// Given: ten runs watched one after the other
// When: the first one's pane is read
// Then: the pictures are the live one and eight stills, and the first run has none
#[test]
fn a_thread_keeps_eight_stills_and_the_pane_pushed_out_has_no_image() {
    let runs: Vec<String> = (0..10).map(|n| format!("run-{n}")).collect();
    let names: Vec<&str> = runs.iter().map(String::as_str).collect();
    let mut rig = Rig::without_tab(&names);
    panes(&mut rig, &names);
    for run in &names {
        choose(&mut rig, run);
        first_frame(&mut rig, 1);
    }
    assert!(view(&rig, "run-9").live);
    assert!(
        view(&rig, "run-0").texture.is_none(),
        "the oldest still went"
    );
    for run in &names[1..9] {
        assert!(view(&rig, run).texture.is_some(), "{run}");
    }
    assert_eq!(rig.state().feature.stopped.len(), MAX_STOPPED_IMAGES);
    assert!(!view(&rig, "run-0").waiting);
    assert_eq!(view(&rig, "run-0").age, None);
}

// Given: A watched in its pane, B's pane also showing a page
// When: A's pane stops showing its page, and later shows it again
// Then: the watch and its data slot are released and A's picture stays; B is not watched in
//       its place; A is watched again when its pane shows it, as it is still the last chosen
#[test]
fn a_pane_that_stops_showing_its_page_lets_the_watch_go_without_another_taking_it() {
    let mut rig = Rig::without_tab(&["run-a", "run-b"]);
    panes(&mut rig, &["run-a", "run-b"]);
    choose(&mut rig, "run-a");
    first_frame(&mut rig, 1);
    let tag = rig.live_tag();

    panes(&mut rig, &["run-b"]);
    assert!(rig.state().feature.live.is_none());
    assert_eq!(rig.core.cancels, [tag]);
    assert!(rig.core.subscriptions.is_empty());
    assert_eq!(rig.core.subscribes(), 1, "B did not take the watch over");
    assert!(view(&rig, "run-a").texture.is_some() && !view(&rig, "run-a").live);
    assert_eq!(rig.state().inbox.usage().0, 0);

    panes(&mut rig, &[]);
    panes(&mut rig, &["run-a"]);
    assert_eq!(rig.core.subscribes(), 2);
}

// Given: a subscription asked for by a pane and not yet answered
// When: the pane stops showing the page, then the answer arrives
// Then: the late subscription is let go, not held
#[test]
fn a_late_subscription_after_the_pane_left_is_released() {
    let mut rig = Rig::without_tab(&["run-a"]);
    panes(&mut rig, &["run-a"]);
    rig.feature().band_observe(target("run-a"));
    rig.harness.run_steps(2);
    let action = {
        let frame = &mut rig.harness.state_mut().frame;
        let at = frame
            .actions
            .iter()
            .position(
                |a| matches!(&a.request, FeatureRequest::Command(c) if subscribe_of(c).is_some()),
            )
            .expect("the subscribe command");
        let action = frame.actions.remove(at);
        frame.actions.clear();
        action
    };
    rig.harness.state_mut().band = Some(Vec::new());
    rig.harness.run_steps(2);
    rig.answer(action);
    rig.pump();
    assert!(rig.state().feature.live.is_none());
    assert!(rig.core.subscriptions.is_empty());
}

// Given: the Browser tab shown with a run, and a pane showing the same run's page
// When: the tab is hidden, then the pane too
// Then: one list and one subscription serve both, the watch stays while either shows it and
//       goes when neither does
#[test]
fn the_tab_and_a_pane_share_one_watch() {
    let mut rig = Rig::new(&["run-a"]);
    panes(&mut rig, &["run-a"]);
    choose(&mut rig, "run-a");
    assert_eq!(rig.core.lists(), 1);
    assert_eq!(rig.core.subscribes(), 1);

    rig.visible(false);
    assert_eq!(rig.core.subscribes(), 1);
    assert!(
        rig.state().feature.live.is_some(),
        "the pane still shows it"
    );
    assert!(rig.core.subscriptions.len() == 1);

    panes(&mut rig, &[]);
    assert!(rig.state().feature.live.is_none());
    assert!(rig.core.subscriptions.is_empty());
}

// Given: the tab's own choice of a run, and a pane showing another run's page
// When: both are drawn
// Then: the pane does not change what the tab chose
#[test]
fn a_pane_never_changes_the_choice_of_the_browser_tab() {
    let mut rig = Rig::new(&["run-a", "run-b"]);
    rig.click("run-a");
    panes(&mut rig, &["run-b"]);
    assert_eq!(
        rig.state().feature.live.as_ref().unwrap().scope.run,
        id("run-a")
    );
    assert_eq!(rig.core.subscribes(), 1);
}

// Given: a run watched from a pane
// When: the window is minimized, then restored
// Then: nothing stays subscribed while minimized and the watch is asked afresh on return
#[test]
fn a_minimized_window_releases_what_a_pane_watches() {
    let mut rig = Rig::without_tab(&["run-a"]);
    panes(&mut rig, &["run-a"]);
    choose(&mut rig, "run-a");
    first_frame(&mut rig, 1);
    let lists = rig.core.lists();

    rig.harness.state_mut().minimized = true;
    rig.pump();
    assert!(rig.state().feature.live.is_none());
    assert!(rig.core.subscriptions.is_empty());
    assert_eq!(rig.core.lists(), lists);

    rig.harness.state_mut().minimized = false;
    rig.pump();
    assert!(rig.state().feature.live.is_some());
    assert_eq!(rig.core.subscribes(), 2);
}

// Given: pictures of a thread's runs, kept as stills
// When: another thread is selected
// Then: no picture and no choice of the old thread stays in any pane
#[test]
fn a_change_of_thread_clears_the_pictures_of_the_panes() {
    let mut rig = Rig::without_tab(&["run-a", "run-b"]);
    panes(&mut rig, &["run-a", "run-b"]);
    choose(&mut rig, "run-a");
    first_frame(&mut rig, 1);
    choose(&mut rig, "run-b");
    rig.core.scopes.clear();
    rig.select("t2");
    assert!(view(&rig, "run-a").texture.is_none());
    assert!(view(&rig, "run-b").texture.is_none());
    assert!(!rig.state().feature.band_is_target(&id("run-b")));
}

// Given: a Subagents tab whose runs were listed, and a page that opens afterwards
// When: time passes up to, and then past, the period of the list
// Then: the run is not offered before the next list, and is offered with it: that period is
//       the longest a page waits to be enabled
#[test]
fn a_new_page_is_enabled_by_the_next_list_at_the_latest() {
    let mut rig = Rig::without_tab(&["run-a"]);
    panes(&mut rig, &[]);
    rig.core.scopes.push(scope("run-b"));
    assert_eq!(availability(&rig, "run-b"), Availability::Unavailable);

    rig.advance(RELIST_PERIOD - Duration::from_secs(1));
    assert_eq!(availability(&rig, "run-b"), Availability::Unavailable);
    assert_eq!(rig.core.lists(), 1);
    rig.advance(Duration::from_secs(1));
    assert_eq!(rig.core.lists(), 2);
    assert_eq!(availability(&rig, "run-b"), Availability::Available);
}

// Given: a run listed, whose page then has no tab left
// When: its pane asks whether the page can be shown
// Then: it cannot
#[test]
fn a_page_with_no_tab_is_not_available() {
    let mut rig = Rig::without_tab(&["run-a"]);
    panes(&mut rig, &["run-a"]);
    choose(&mut rig, "run-a");
    first_frame(&mut rig, 1);
    assert_eq!(availability(&rig, "run-a"), Availability::Available);
    rig.feature()
        .live
        .as_mut()
        .unwrap()
        .snapshot
        .as_mut()
        .unwrap()
        .tabs
        .clear();
    assert_eq!(availability(&rig, "run-a"), Availability::Unavailable);
}

// Given: a page watched from a pane, then the core revokes it (the last browser tab closed)
// When: its pane asks whether the page can be shown, before the next list of runs
// Then: it cannot; a watch that only ended leaves it available; a new page of the run is
//       offered again with the next list
#[test]
fn a_revoked_page_is_not_offered_before_the_next_list_and_a_new_one_is() {
    let mut rig = Rig::without_tab(&["run-a"]);
    panes(&mut rig, &["run-a"]);
    choose(&mut rig, "run-a");
    first_frame(&mut rig, 1);

    panes(&mut rig, &[]);
    assert_eq!(
        availability(&rig, "run-a"),
        Availability::Available,
        "only the watch ended"
    );
    panes(&mut rig, &["run-a"]);

    rig.core.revoked.push(scope("run-a"));
    rig.event(ObservationState::Revoked);
    assert_eq!(availability(&rig, "run-a"), Availability::Unavailable);
    assert_eq!(rig.core.lists(), 1, "no list was read to find out");

    rig.core.scopes = vec![scope_gen("run-a", 2)];
    rig.advance(RELIST_PERIOD);
    assert_eq!(availability(&rig, "run-a"), Availability::Available);
}
