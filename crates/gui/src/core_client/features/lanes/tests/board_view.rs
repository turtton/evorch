//! What the drawn board says and offers: its two widths, the badge of each lane, its counts
//! and warnings, and the pictures opened in place.
use super::board::pull_request_changed;
use super::*;
use crate::core_client::decisions::Target;
use egui_kittest::Harness;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use web_time::Instant;
use workbench_protocol::namespaces::artifacts::ArtifactRef;

/// What the core answers the board with.
struct Core {
    lanes: Value,
    detached: Value,
    attention: Value,
    detail: Value,
}

fn core(rows: Vec<Value>) -> Core {
    Core {
        lanes: page(rows),
        detached: page(Vec::new()),
        attention: json!({"groups": []}),
        detail: lane_detail("a", &[]),
    }
}

fn page(items: Vec<Value>) -> Value {
    json!({"items": items, "snapshot_revision": "1"})
}

fn reported(id: &str, status: &str) -> Value {
    let mut lane = summary(id, "attached", 3);
    lane["latest_report_status"] = json!(status);
    lane
}

fn lane_detail(id: &str, refs: &[Value]) -> Value {
    json!({"summary": summary(id, "attached", 3),
        "latest_report": {"seq": "4", "status": "working", "summary": "done",
            "needs_human": false, "management_revision": "3", "brief_revision": "2",
            "artifact_refs": refs, "created_at": "1"},
        "delivery": {"held": false, "pending_count": 0}, "attention": []})
}

fn items(lane: &str, count: usize) -> Vec<Value> {
    (0..count)
        .map(|index| {
            json!({"id": format!("item-{lane}-{index}"), "lane": lane, "lead_thread": "lead",
                "management_revision": "3", "revision": "1",
                "kind": {"type": "wake_suppressed", "payload": {"guard_revision": "1"}},
                "since": "1", "summary": "s", "evidence_refs": [], "available_actions": []})
        })
        .collect()
}

fn group(lane: &str, count: usize) -> Value {
    json!({"lane": lane, "management_revision": "3", "items": items(lane, count)})
}

impl Core {
    fn reply(&self, action: &FeatureAction) -> Option<FeatureReply> {
        let FeatureRequest::Query(query) = &action.request else {
            return None;
        };
        let lanes_reply = |kind: &str, payload: &Value| {
            query_reply(json!({"type": "lanes", "payload": {"type": kind, "payload": payload}}))
        };
        Some(match query {
            Query::Lanes(LanesQuery::ListLanes(q)) if q.detached => {
                lanes_reply("lanes", &self.detached)
            }
            Query::Lanes(LanesQuery::ListLanes(_)) => lanes_reply("lanes", &self.lanes),
            Query::Lanes(LanesQuery::ListLeadAttention(_)) => {
                lanes_reply("lead_attention", &self.attention)
            }
            Query::Lanes(LanesQuery::GetLane { .. }) => lanes_reply("lane", &self.detail),
            Query::Execution(ExecutionQuery::ListRunDetails(_)) => roots(vec!["run-lead"]),
            _ => return board_reply(action),
        })
    }
}

/// Draws and answers from `core` until the screen asks for nothing more; returns the lanes
/// whose detail it asked for.
fn serve(screen: &mut Harness<'_, Screen>, core: &Core) -> Vec<String> {
    let mut details = Vec::new();
    loop {
        let actions = requested(screen);
        if actions.is_empty() {
            return details;
        }
        for action in actions {
            if let FeatureRequest::Query(Query::Lanes(LanesQuery::GetLane { lane_id })) =
                &action.request
            {
                details.push(lane_id.as_str().to_owned());
            }
            if let Some(reply) = core.reply(&action) {
                screen.state_mut().feature.reply(action.tag, reply);
            }
        }
    }
}

/// [`serve`] once the frames that follow a press or a tick are drawn: a row declares what it
/// holds as it is drawn, and the read leaves in the pass after that.
fn settle(screen: &mut Harness<'_, Screen>, core: &Core) -> Vec<String> {
    screen.run_steps(4);
    serve(screen, core)
}

/// The board of `core` under a clock that moves only by the second value.
fn clocked_board(core: &Core) -> (Harness<'static, Screen>, impl Fn(Duration)) {
    let now = Arc::new(Mutex::new(Instant::now()));
    let clock = now.clone();
    let feature = LanesFeature {
        clock: Clock::from_fn(move || *clock.lock().unwrap()),
        ..LanesFeature::default()
    };
    let mut screen = screen(Box::new(feature), Some("lead"));
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(900.0, 900.0));
    serve(&mut screen, core);
    (screen, move |by| *now.lock().unwrap() += by)
}

fn board(core: &Core, width: f32) -> Harness<'static, Screen> {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(width, 900.0));
    serve(&mut screen, core);
    screen
}

fn expand(screen: &mut Harness<'_, Screen>, core: &Core, lane: &str) {
    screen
        .get_by_role_and_label(Role::Button, &format!("objective {lane}"))
        .click();
    serve(screen, core);
    screen.run_steps(4);
}

fn jump(screen: &Harness<'_, Screen>) -> Option<Target> {
    screen.state().frame.open_decision.clone()
}

// Given: a lane with a report, at 400 and at 900 wide
// When: its row is expanded
// Then: the milestones and the report are one column when narrow and two when wide, and
//       nothing of the row runs past the pane
#[test]
fn an_expanded_row_is_one_column_narrow_and_two_wide_and_fits() {
    for width in [400.0, 900.0] {
        let core = core(vec![reported("a", "working")]);
        let mut screen = board(&core, width);
        expand(&mut screen, &core, "a");

        let milestones = screen.get_by_label("Milestones").rect();
        let report = screen.get_by_label("#4 done").rect();
        if width < 561.0 {
            assert!(report.top() > milestones.bottom(), "{width}: {report:?}");
        } else {
            assert!(report.left() > milestones.right(), "{width}: {report:?}");
        }
        for name in [
            "Detach lane",
            "Discard…",
            "Collapse lane",
            "lane · attached",
            "No artifacts or PR in this report.",
        ] {
            // The row and its expanded card each carry the policy badge.
            for node in screen.get_all_by_label(name) {
                let rect = node.rect();
                assert!(rect.right() <= width, "{width}: {name} {rect:?}");
            }
        }
    }
}

// Given: a wide board whose attention is not read yet
// When: it arrives and adds a badge to the row
// Then: the actions of the row are where they were, discard, complete and detach from the left
#[test]
fn the_row_actions_do_not_move_when_a_badge_arrives() {
    let mut core = core(vec![reported("a", "working")]);
    core.attention = json!({"groups": [group("a", 3)]});
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(900.0, 900.0));
    let mut held = Vec::new();
    for action in requested(&mut screen) {
        if matches!(
            &action.request,
            FeatureRequest::Query(Query::Lanes(LanesQuery::ListLeadAttention(_)))
        ) {
            held.push(action);
        } else if let Some(reply) = core.reply(&action) {
            screen.state_mut().feature.reply(action.tag, reply);
        }
    }
    screen.run_steps(4);
    let actions = |screen: &Harness<'_, Screen>| {
        ["Discard…", "Close by human decision…", "Detach lane"]
            .map(|name| screen.get_by_label(name).rect())
    };
    let before = actions(&screen);
    assert!(before[0].right() <= before[1].left() && before[1].right() <= before[2].left());
    for action in held {
        let reply = core.reply(&action).unwrap();
        screen.state_mut().feature.reply(action.tag, reply);
    }
    screen.run_steps(4);
    screen.get_by_label("Needs you · 3");
    assert_eq!(actions(&screen), before);
}

// Given: lanes with nothing, one item, a cut-off list of items, only unreadable items and no
//        group at all
// When: the board is drawn and a badge is pressed
// Then: each row says exactly what is known of it, the lanes with something come first, and the
//       press asks Decisions for that lane
#[test]
fn each_row_says_what_waits_and_the_lanes_with_something_come_first() {
    let mut core = core(
        ["a", "b", "c", "d", "e"]
            .map(|id| reported(id, "working"))
            .to_vec(),
    );
    let mut cut = group("c", 1);
    cut["more"] = json!(true);
    core.attention = json!({"groups": [
        group("a", 0),
        group("b", 2),
        cut,
        {"lane": "d", "management_revision": "3", "items": [], "unreadable": ["report"]},
    ]});
    let mut screen = board(&core, 900.0);

    screen.get_by_label("Needs you ›");
    screen.get_by_label("Attention unclear ›");
    screen.get_by_label("Attention ?").hover();
    screen.run_steps(4);
    screen.get_by_label("Not in the attention listing");
    assert_eq!(screen.query_all_by_label_contains("Needs you").count(), 2);
    let top = |lane: &str| {
        screen
            .get_by_role_and_label(Role::Button, &format!("objective {lane}"))
            .rect()
            .top()
    };
    let order = [top("b"), top("c"), top("a"), top("d"), top("e")];
    assert!(order.is_sorted(), "{order:?}");

    screen.get_by_label("Needs you · 2").click();
    screen.run_steps(2);
    assert_eq!(jump(&screen), Some(Target::Lane(LaneId::new("b").unwrap())));
}

// Given: a lane the attention listing has not named, before the listing is read and when the
//        listing has a further page
// When: its mark is hovered
// Then: it says why nothing is known and never that nothing waits
#[test]
fn an_unknown_lane_says_why_nothing_is_known() {
    let core = core(vec![reported("a", "working")]);
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(900.0, 900.0));
    let first = requested(&mut screen);
    for action in first {
        if let FeatureRequest::Query(Query::Lanes(LanesQuery::ListLanes(q))) = &action.request
            && !q.detached
        {
            let reply = core.reply(&action).unwrap();
            screen.state_mut().feature.reply(action.tag, reply);
        }
    }
    screen.run_steps(2);
    screen.get_by_label("Attention ?").hover();
    screen.run_steps(4);
    screen.get_by_label("Reading lane attention…");

    let mut later = core;
    later.attention = json!({"groups": [], "next_after": "p2"});
    let mut screen = board(&later, 900.0);
    screen.get_by_label("Attention ?").hover();
    screen.run_steps(4);
    screen.get_by_label("Not on the loaded attention pages");
}

// Given: a list with a further page, then the whole list
// When: the board is drawn
// Then: the filters count lanes and offer no further page only when the list is complete, and a
//       chosen filter shows only its lanes
#[test]
fn filters_count_only_a_complete_list_and_show_only_their_lanes() {
    let mut core = core(vec![reported("a", "working"), reported("b", "working")]);
    core.lanes["next_cursor"] = json!("c");
    let screen = board(&core, 900.0);
    screen.get_by_role_and_label(Role::Button, "Show more");
    screen.get_by_role_and_label(Role::Button, "Working");
    assert!(screen.query_by_label("Working 2").is_none());

    core.lanes = page(vec![reported("a", "working"), reported("b", "working")]);
    let mut screen = board(&core, 900.0);
    assert!(screen.query_by_label("Show more").is_none());
    screen.get_by_role_and_label(Role::Button, "Working 2");
    screen
        .get_by_role_and_label(Role::Button, "Blocked 0")
        .click();
    screen.run_steps(2);
    screen.get_by_label("No loaded lane is blocked");
    assert!(screen.query_by_label("objective a").is_none());
}

// Given: a list read over two pages, each naming lanes it could not read
// When: the board is drawn
// Then: each id is named once, the omitted number is not added up, and nothing is counted
#[test]
fn unreadable_lanes_of_both_pages_are_named_once_and_nothing_is_counted() {
    let mut core = core(vec![reported("a", "working")]);
    core.lanes["next_cursor"] = json!("c");
    core.lanes["unreadable_lanes"] = json!({"lane_ids": ["lane-8"], "omitted": 2});
    let mut screen = board(&core, 900.0);
    core.lanes = page(vec![reported("b", "working")]);
    core.lanes["unreadable_lanes"] = json!({"lane_ids": ["lane-8", "lane-9"], "omitted": 2});
    screen
        .get_by_role_and_label(Role::Button, "Show more")
        .click();
    serve(&mut screen, &core);

    screen.get_by_label(
        "Some lanes could not be read and are not listed: lane-8, lane-9 (and 2 more).",
    );
    screen.get_by_role_and_label(Role::Button, "Working");
    assert!(
        screen
            .query_by_label("This thread manages no lanes.")
            .is_none()
    );
}

// Given: one detached lane read in a complete list
// When: the list is read again and that read fails
// Then: the fold counts the lane only while the list is complete
#[test]
fn the_detached_fold_counts_only_a_complete_list() {
    let mut core = core(Vec::new());
    core.detached = page(vec![summary("d", "detached", 4)]);
    let mut screen = board(&core, 900.0);
    screen.get_by_label("Detached lanes · 1");
    screen.get_by_label("This thread manages no lanes.");

    screen
        .state_mut()
        .feature
        .event(&lane_changed(json!({"lane_id": "d",
        "thread_id": "thread-d", "lead_thread_id": "lead", "policy": "detached",
        "management_revision": "5", "brief_revision": "2", "objective_preview": "objective d",
        "generation": "1", "start": "started", "last_activity_at": "1", "revision": "1"})));
    let again = requested(&mut screen);
    screen.get_by_label("Detached lanes · 1 shown");
    let tag = tag_of(&again, is_detached_list);
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Err(FeatureError::new("the core went away"))),
    );
    screen.get_by_label("Detached lanes · 1 shown");
}

// Given: an expanded lane whose report asks for a person while an item of it waits
// When: the board is drawn
// Then: the only `Needs you` is the badge that opens Decisions, and the report says in other
//       words that it asks for a person
#[test]
fn a_report_that_asks_for_a_person_adds_no_second_needs_you() {
    let mut core = core(vec![reported("a", "working")]);
    core.attention = json!({"groups": [group("a", 1)]});
    core.detail["latest_report"]["needs_human"] = json!(true);
    let mut screen = board(&core, 900.0);
    expand(&mut screen, &core, "a");

    screen.get_by_label("Report asks for a person");
    assert_eq!(screen.query_all_by_label_contains("Needs you").count(), 1);
    screen.get_by_label("Show in Decisions").click();
    screen.run_steps(2);
    assert_eq!(jump(&screen), Some(Target::Lane(LaneId::new("a").unwrap())));
}

// Given: an expanded lane whose report names a picture and a page of the lane's conversation
// When: the picture is pressed, then closed
// Then: it opens in its row within 960 by 540 without any further read or a change of the
//       selected thread, and the page stays in its own conversation
#[test]
fn a_picture_of_a_report_opens_in_place_and_a_page_of_another_thread_does_not() {
    let resolved: Vec<Value> =
        serde_json::from_str(include_str!("../../../ref_chips/h1_refs.json")).unwrap();
    let mut core = core(vec![reported("a", "working")]);
    core.detail = lane_detail("a", &resolved[..2]);
    let reference: ArtifactRef =
        serde_json::from_value(resolved[0]["resolution"]["metadata"]["reference"].clone()).unwrap();
    let mut screen = board(&core, 900.0);
    expand(&mut screen, &core, "a");
    screen.get_by_label("Picture shown in its own conversation");
    assert!(screen.state().cache.card_snapshots.ready(
        &reference,
        egui::ColorImage::filled([1920, 1080], egui::Color32::RED),
        std::slice::from_ref(&reference),
    ));
    screen.run_steps(4);
    assert!(screen.query_by_label("shot.png shown in place").is_none());

    screen
        .get_by_role_and_label(Role::Image, "Preview of shot.png")
        .click();
    screen.run_steps(4);
    let shown = screen.get_by_label("shot.png shown in place").rect();
    assert!(shown.width() > 160.0 && shown.width() <= 960.0, "{shown:?}");
    assert!(
        shown.height() <= 540.0 && shown.right() <= 900.0,
        "{shown:?}"
    );
    // The chip and the picture in place both say the media type.
    assert_eq!(screen.query_all_by_label("image/png").count(), 2);
    assert!(requested(&mut screen).is_empty());
    assert_eq!(
        screen
            .state()
            .selection
            .thread
            .as_ref()
            .map(ThreadId::as_str),
        Some("lead")
    );

    screen.get_by_label("Close shot.png").click();
    screen.run_steps(4);
    assert!(screen.query_by_label("shot.png shown in place").is_none());
}

// Given: an expanded working lane whose detail is read again on every tick
// When: a filter hides its row while the lane and its pull request change and ticks pass
// Then: its detail is not asked for until the filter is cleared, and the row is still expanded
#[test]
fn an_expanded_row_a_filter_hides_reads_no_detail_until_it_is_shown_again() {
    let core = core(vec![reported("a", "working"), reported("b", "blocked")]);
    let (mut screen, advance) = clocked_board(&core);
    screen
        .get_by_role_and_label(Role::Button, "objective a")
        .click();
    assert_eq!(settle(&mut screen, &core), ["a"]);
    advance(BOARD_TICK);
    assert_eq!(settle(&mut screen, &core), ["a"]);

    screen
        .get_by_role_and_label(Role::Button, "Blocked 1")
        .click();
    assert_eq!(settle(&mut screen, &core), Vec::<String>::new());
    assert!(screen.query_by_label("objective a").is_none());
    for _ in 0..2 {
        screen
            .state_mut()
            .feature
            .event(&lane_changed(reported("a", "working")));
        screen
            .state_mut()
            .feature
            .event(&pull_request_changed("thread-a"));
        advance(BOARD_TICK);
        assert_eq!(settle(&mut screen, &core), Vec::<String>::new());
    }

    screen
        .get_by_role_and_label(Role::Button, "Blocked 1")
        .click();
    assert_eq!(settle(&mut screen, &core), ["a"]);
    screen.run_steps(4);
    screen.get_by_label("Collapse lane");
}

// Given: a complete list, empty or with one lane, whose next read fails
// When: Retry is pressed and the answer is still awaited
// Then: nothing is counted and the lead is not said to manage no lanes
#[test]
fn a_retried_list_is_neither_counted_nor_called_empty_before_its_answer() {
    for rows in [Vec::new(), vec![reported("a", "working")]] {
        let empty = rows.is_empty();
        let core = core(rows);
        let (mut screen, advance) = clocked_board(&core);
        advance(BOARD_TICK);
        for action in requested(&mut screen) {
            let failed = matches!(&action.request, FeatureRequest::Query(q) if is_list(q));
            let reply = if failed {
                Some(FeatureReply::Query(Err(FeatureError::new(
                    "the core went away",
                ))))
            } else {
                core.reply(&action)
            };
            if let Some(reply) = reply {
                screen.state_mut().feature.reply(action.tag, reply);
            }
        }
        screen.run_steps(2);
        screen.get_by_label("Retry loading lanes").click();
        let again = requested(&mut screen);
        tag_of(&again, is_list);

        assert!(
            screen
                .query_by_label("This thread manages no lanes.")
                .is_none()
        );
        if !empty {
            screen.get_by_role_and_label(Role::Button, "Working");
            assert!(screen.query_by_label("Working 1").is_none());
        }
    }
}
