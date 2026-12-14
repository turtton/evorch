//! The Agents list on All: the thread's own subagents and the subagents under its lanes as one
//! list, newest first, whichever it is, and a local page that arrives late only appends to what
//! is shown.
use super::*;
use crate::core_client::subagent_panes::scope::LaneRow;
use crate::theme::tokens::ThreadRunPhase;
use egui::vec2;
use workbench_protocol::views::{RunPhase, RunRole};

/// A run id of the time-ordered form whose last digit `c` stands for when it was created.
fn rid(c: char) -> String {
    format!("run-01k{}{c}", "0".repeat(22))
}

/// The local subagent `c` of the root, named `name-<id>` by the listing.
fn local(c: char) -> Value {
    run(&rid(c), Some("root"), "active", "live", 0)
}

fn lane_row(c: char) -> LaneRow {
    LaneRow {
        thread: ThreadId::new(format!("lane-{c}")).unwrap(),
        project: ProjectId::new("p").unwrap(),
        lane: format!("Lane {c}"),
        run: RunId::new(rid(c)).unwrap(),
        role: RunRole::Worker,
        phase: RunPhase::Running,
        waiting_kind: None,
        shown: ThreadRunPhase::Running,
    }
}

/// The scope All, with the lane rows of `chars`, which are newest first.
fn all_with_lanes(screen: &mut Harness<'_, Screen>, chars: &str) {
    let view = ListView {
        filter: true,
        local: true,
        lanes: true,
        rows: chars.chars().map(lane_row).collect(),
        ..ListView::default()
    };
    screen
        .state_mut()
        .feature
        .as_execution_mut()
        .expect("the execution feature")
        .set_agents(&view);
}

fn tall() -> Harness<'static, Screen> {
    let mut screen = rooted();
    screen.set_size(vec2(900.0, 2400.0));
    screen.state_mut().in_pane = true;
    screen
}

fn local_label(c: char) -> String {
    format!("name-{}", rid(c))
}

fn lane_label(c: char) -> String {
    format!("Lane · Lane {c}")
}

/// The rows of `local` and `lanes` that are drawn, top to bottom, each as `l<char>` for a run of
/// the thread and `n<char>` for a run under a lane.
fn drawn(screen: &Harness<'_, Screen>, local: &str, lanes: &str) -> Vec<String> {
    let mut rows: Vec<(f32, String)> = Vec::new();
    for c in local.chars() {
        if let Some(node) = screen.query_by_label(&local_label(c)) {
            rows.push((node.rect().min.y, format!("l{c}")));
        }
    }
    for c in lanes.chars() {
        if let Some(node) = screen.query_by_label(&lane_label(c)) {
            rows.push((node.rect().min.y, format!("n{c}")));
        }
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.into_iter().map(|(_, row)| row).collect()
}

fn top_of(screen: &Harness<'_, Screen>, c: char) -> f32 {
    screen.get_by_label(&local_label(c)).rect().min.y
}

// Given: All, with lane rows z, x and h, and a thread whose own subagents come in two pages:
//        y and w, then k and g (a later letter is a newer run)
// When: nothing of the local list is read, then its first page, then its second is read
// Then: no lane row is shown before the first page is in; then z, y, x and w are, in that
//       order, with h left out because the next page may hold a newer run; then the second page
//       only appends k, h and g, below, and the rows shown before stay where they were
#[test]
fn a_late_local_page_only_appends_to_the_merged_list() {
    let mut screen = tall();
    all_with_lanes(&mut screen, "zxh");
    let first = asked(&mut screen);
    assert!(
        drawn(&screen, "", "zxh").is_empty(),
        "no lane row before the first local page is in"
    );

    answer(
        &mut screen,
        runs_tag(&first),
        runs_reply(vec![local('y'), local('w')], true),
    );
    let second = asked(&mut screen);
    assert_eq!(
        drawn(&screen, "ywkg", "zxh"),
        ["nz", "ly", "nx", "lw"],
        "h waits for the page that may come"
    );
    let before: Vec<f32> = ['y', 'w'].iter().map(|c| top_of(&screen, *c)).collect();

    answer(
        &mut screen,
        runs_tag(&second),
        runs_reply(vec![local('k'), local('g')], false),
    );
    assert_eq!(
        drawn(&screen, "ywkg", "zxh"),
        ["nz", "ly", "nx", "lw", "lk", "nh", "lg"]
    );
    let after: Vec<f32> = ['y', 'w'].iter().map(|c| top_of(&screen, *c)).collect();
    assert_eq!(before, after, "the rows shown before did not move");
}

// Given: All, with lane rows, and a thread with no subagents of its own
// When: its first page comes back empty and complete
// Then: every lane row is shown, newest first
#[test]
fn an_empty_local_list_leaves_the_lane_rows_as_they_are() {
    let mut screen = tall();
    all_with_lanes(&mut screen, "eca");
    let first = asked(&mut screen);
    answer(&mut screen, runs_tag(&first), runs_reply(vec![], false));
    assert_eq!(drawn(&screen, "", "eca"), ["ne", "nc", "na"]);
}

// Given: All, with lane rows, and a first page of the thread's own subagents that fails
// When: the failure is shown, and then Retry is pressed and answered
// Then: the lane rows are shown meanwhile, and Retry's page puts its row among them newest first
#[test]
fn a_failed_first_page_keeps_the_lane_rows_and_a_retry_merges_its_page() {
    let mut screen = tall();
    all_with_lanes(&mut screen, "ec");
    let first = asked(&mut screen);
    answer(
        &mut screen,
        runs_tag(&first),
        FeatureReply::Query(Err(FeatureError::new("page failed"))),
    );
    screen.get_by_label("Retry loading runs");
    assert!(screen.query_by_label_contains("Could not load").is_none());
    assert_eq!(drawn(&screen, "d", "ec"), ["ne", "nc"]);

    screen.get_by_label("Retry loading runs").click();
    let retry = asked(&mut screen);
    answer(
        &mut screen,
        runs_tag(&retry),
        runs_reply(vec![local('d')], false),
    );
    assert_eq!(drawn(&screen, "d", "ec"), ["ne", "ld", "nc"]);
}

// Given: All, with the lane rows j and c, and a first local page [h] with another page after it
// When: that next page fails, and then Retry is pressed and its page read
// Then: the displayed rows stay, and the lane row older than the last local run is shown after
//       them, and stay while Retry is read; the page it brings is then placed by age
#[test]
fn a_failed_next_page_keeps_the_shown_rows_and_releases_the_older_lane_rows() {
    let mut screen = tall();
    all_with_lanes(&mut screen, "jc");
    let first = asked(&mut screen);
    answer(
        &mut screen,
        runs_tag(&first),
        runs_reply(vec![local('h')], true),
    );
    assert_eq!(drawn(&screen, "h", "jc"), ["nj", "lh"]);
    let more = asked(&mut screen);
    answer(
        &mut screen,
        runs_tag(&more),
        FeatureReply::Query(Err(FeatureError::new("page failed"))),
    );
    assert_eq!(drawn(&screen, "h", "jc"), ["nj", "lh", "nc"]);

    screen.get_by_label("Retry loading runs").click();
    let retry = asked(&mut screen);
    assert_eq!(
        drawn(&screen, "h", "jc"),
        ["nj", "lh", "nc"],
        "the rows stay while the retry is read"
    );
    answer(
        &mut screen,
        runs_tag(&retry),
        runs_reply(vec![local('d')], false),
    );
    assert_eq!(drawn(&screen, "dh", "jc"), ["nj", "lh", "ld", "nc"]);
}

// Given: a thread with two earlier roots that have subagents, other than its current root
// When: the list is drawn
// Then: the earlier roots are offered newest first
#[test]
fn earlier_roots_are_offered_newest_first() {
    let mut screen = rooted();
    let (older, newer) = (rid('a'), rid('b'));
    for id in [&older, &newer] {
        add_root(&mut screen, "t1", id);
        let child = serde_json::from_value(
            run(&format!("{id}-kid"), Some(id), "active", "live", 0)["summary"].clone(),
        )
        .unwrap();
        screen
            .state_mut()
            .cache
            .runs
            .insert(format!("{id}-kid"), child);
    }
    let first = asked(&mut screen);
    answer(&mut screen, execution_tag(&first), execution_reply(false));
    let listing = asked(&mut screen);
    answer(&mut screen, runs_tag(&listing), runs_reply(vec![], false));
    let top = |id: &str| {
        screen
            .get_by_label(&format!("{id} · Subagents (1)"))
            .rect()
            .min
            .y
    };
    assert!(
        top("run-01k0000000000000000000000b") < top("run-01k0000000000000000000000a"),
        "the newer root comes first"
    );
}

// Given: the thread's own subagents in an order that is not newest first, as a core that does not
//        sort them would give, and lane rows newest first
// When: they are merged with no page to come, and with one to come
// Then: every local row is kept in the order given with the lane rows placed among them, and
//       what a page to come holds back is only the lane rows older than the last local row
#[test]
fn merging_never_drops_a_local_row_and_holds_back_only_older_lane_rows() {
    let locals: Vec<RunDetail> = ['b', 'z', 'd']
        .map(|c| serde_json::from_value(local(c)).unwrap())
        .into();
    let lanes: Vec<LaneRow> = ['y', 'c', 'a'].map(lane_row).into();
    let spell = |merged: Vec<Merged<'_>>| -> Vec<String> {
        merged
            .into_iter()
            .map(|row| match row {
                Merged::Local(run) => format!(
                    "l{}",
                    &run.summary.id.as_str()[run.summary.id.as_str().len() - 1..]
                ),
                Merged::Lane(row) => {
                    format!("n{}", &row.run.as_str()[row.run.as_str().len() - 1..])
                }
            })
            .collect()
    };
    assert_eq!(
        spell(merge_rows(&locals, &lanes, false)),
        ["ny", "nc", "lb", "lz", "ld", "na"]
    );
    assert_eq!(
        spell(merge_rows(&locals, &lanes, true)),
        ["ny", "nc", "lb", "lz", "ld"]
    );
    assert!(merge_rows(&[], &lanes, true).is_empty());
    assert_eq!(spell(merge_rows(&[], &lanes, false)), ["ny", "nc", "na"]);
}

fn lane_top_of(screen: &Harness<'_, Screen>, c: char) -> f32 {
    screen.get_by_label(&lane_label(c)).rect().min.y
}

// Given: All, with the lane rows j, g and c, a first local page [h] with another page after it,
//        and that next page failed, so that c is shown below h
// When: Retry is pressed, read, and brings [f] with yet another page after it, and that page
//        [e, b] is then read the usual way
// Then: while Retry is read nothing moves; once it is read c is held back again, so the rows
//       are j, h, g, f; and the usual page only appends e, c and b below them, with the four
//       rows shown before where they were
#[test]
fn a_page_after_a_recovered_retry_only_appends_again() {
    let mut screen = tall();
    all_with_lanes(&mut screen, "jgc");
    let first = asked(&mut screen);
    answer(
        &mut screen,
        runs_tag(&first),
        runs_reply(vec![local('h')], true),
    );
    let more = asked(&mut screen);
    answer(
        &mut screen,
        runs_tag(&more),
        FeatureReply::Query(Err(FeatureError::new("page failed"))),
    );
    assert_eq!(drawn(&screen, "hfeb", "jgc"), ["nj", "lh", "ng", "nc"]);

    screen.get_by_label("Retry loading runs").click();
    let retry = asked(&mut screen);
    assert_eq!(
        drawn(&screen, "hfeb", "jgc"),
        ["nj", "lh", "ng", "nc"],
        "nothing moves while Retry is read"
    );
    answer(
        &mut screen,
        runs_tag(&retry),
        runs_reply(vec![local('f')], true),
    );
    let next = asked(&mut screen);
    assert_eq!(
        drawn(&screen, "hfeb", "jgc"),
        ["nj", "lh", "ng", "lf"],
        "c waits again for the pages that may come"
    );
    let before = (
        lane_top_of(&screen, 'j'),
        top_of(&screen, 'h'),
        lane_top_of(&screen, 'g'),
        top_of(&screen, 'f'),
    );

    answer(
        &mut screen,
        runs_tag(&next),
        runs_reply(vec![local('e'), local('b')], false),
    );
    assert_eq!(
        drawn(&screen, "hfeb", "jgc"),
        ["nj", "lh", "ng", "lf", "le", "nc", "lb"]
    );
    let after = (
        lane_top_of(&screen, 'j'),
        top_of(&screen, 'h'),
        lane_top_of(&screen, 'g'),
        top_of(&screen, 'f'),
    );
    assert_eq!(before, after, "the rows shown before did not move");
}
