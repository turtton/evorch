//! The lanes feature drawn headless: lanes are read from the ledger, every
//! operation names the revision and the lead's root run the screen showed, and
//! an answer for a lane or lead no longer shown is dropped.
use super::*;
use crate::core_client::features::execution::tests::{
    Screen, answer, asked as requested, command_of, ok_command, query_of, query_reply, screen,
    tool_committed,
};
use crate::core_client::features::{FeatureAction, FeatureRequest};
use crate::panes::lane_widgets::{
    CHANGED_ACKNOWLEDGE, CHANGED_WARNING, CHECKING_BLOCKER, NOT_SENT_NOTICE, STALE_NOTICE,
};
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::{Value, json};
use workbench_protocol::lane_management::ManagedLanePolicy;

/// The reply to a read only the board makes: a plan of nothing, and nothing that waits for
/// the person.
fn board_reply(action: &FeatureAction) -> Option<FeatureReply> {
    let zeros = json!({"pending": 0, "in_progress": 0, "completed": 0, "blocked": 0,
        "interrupted": 0});
    let progress = json!({"node_count": 0, "leaf_count": 0, "leaf_counts": zeros,
        "weighted_ppm": zeros});
    let FeatureRequest::Query(query) = &action.request else {
        return None;
    };
    Some(match query {
        Query::Lanes(LanesQuery::ListLeadAttention(_)) => query_reply(
            json!({"type": "lanes", "payload": {"type": "lead_attention",
            "payload": {"groups": []}}}),
        ),
        Query::Lanes(LanesQuery::ListLaneRecordIssues(_)) => query_reply(
            json!({"type": "lanes", "payload": {"type": "lane_record_issues",
            "payload": {"items": [], "snapshot_revision": "1"}}}),
        ),
        Query::Execution(ExecutionQuery::GetConversationPlan(q)) => query_reply(
            json!({"type": "execution", "payload": {"type": "conversation_plan", "payload": {
            "thread": q.thread, "plan_id": null, "revision": "0", "progress": progress,
            "updated_at_unix_ms": null, "lane_leaves": 0}}}),
        ),
        Query::Execution(ExecutionQuery::ReadConversationPlanTree(_)) => query_reply(
            json!({"type": "execution", "payload": {"type": "conversation_plan_tree",
            "payload": {"plan_id": null, "revision": "0", "progress": progress,
            "nodes": [], "next_cursor": null}}}),
        ),
        _ => return None,
    })
}

/// What the screen asked for, with the board's own reads answered by [`board_reply`].
fn asked(screen: &mut egui_kittest::Harness<'_, Screen>) -> Vec<FeatureAction> {
    let mut rest = Vec::new();
    loop {
        let actions = requested(screen);
        if actions.is_empty() {
            return rest;
        }
        for action in actions {
            match board_reply(&action) {
                Some(reply) => screen.state_mut().feature.reply(action.tag, reply),
                None => rest.push(action),
            }
        }
    }
}

/// Opens the board's fold of detached lanes, titled `title`.
fn unfold(screen: &mut egui_kittest::Harness<'_, Screen>, title: &str) {
    screen.get_by_label(title).click();
    screen.run_steps(2);
}

fn summary(id: &str, policy: &str, revision: u64) -> Value {
    json!({"lane_id": id, "thread_id": format!("thread-{id}"), "lead_thread_id": "lead",
        "policy": policy, "management_revision": revision.to_string(), "brief_revision": "2",
        "objective_preview": format!("objective {id}"), "root_run": "run-lane", "generation": "1",
        "start": "started", "last_activity_at": "1700000000000", "revision": "1"})
}

fn lanes(items: Vec<Value>) -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lanes", "payload": {
        "items": items, "snapshot_revision": "1"}}}),
    )
}

/// A page of lanes with a following page behind `cursor`.
fn lanes_then(items: Vec<Value>, cursor: &str) -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lanes", "payload": {
        "items": items, "next_cursor": cursor, "snapshot_revision": "1"}}}),
    )
}

fn detail(id: &str, held: bool, revision: u64) -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lane", "payload": {
        "summary": summary(id, "attached", revision),
        "latest_report": {"seq": "4", "status": "ready", "summary": "done", "needs_human": false,
            "management_revision": "3", "brief_revision": "1", "created_at": "1700000000001"},
        "ready": {"report_seq": "4", "brief_revision": "1", "brief_changed_since": true,
            "readiness": "unreviewed"},
        "delivery": {"held": held, "pending_count": if held { 2 } else { 0 }},
        "attention": []}}}),
    )
}

fn roots(items: Vec<&str>) -> FeatureReply {
    let items: Vec<Value> = items
        .into_iter()
        .map(|id| {
            json!({"summary": {"id": id, "thread": "lead", "role": "orchestrator",
                "phase": "running", "revision": "1"},
                "name": id, "lifecycle": "active", "source": "live", "child_count": 0,
                "revision": "1"})
        })
        .collect();
    query_reply(
        json!({"type": "execution", "payload": {"type": "run_details", "payload": {
        "items": items, "snapshot_revision": "1"}}}),
    )
}

fn tag_of(actions: &[FeatureAction], wanted: impl Fn(&Query) -> bool) -> u64 {
    actions
        .iter()
        .find(|a| matches!(&a.request, FeatureRequest::Query(q) if wanted(q)))
        .expect("the query was asked for")
        .tag
}

fn is_list(query: &Query) -> bool {
    matches!(query, Query::Lanes(LanesQuery::ListLanes(list)) if !list.detached)
}

fn is_detached_list(query: &Query) -> bool {
    matches!(query, Query::Lanes(LanesQuery::ListLanes(list)) if list.detached)
}

fn is_roots(query: &Query) -> bool {
    matches!(query, Query::Execution(ExecutionQuery::ListRunDetails(_)))
}

fn manage_of(action: &FeatureAction) -> &ManageLane {
    match command_of(action) {
        Command::Lanes(LanesCommand::ManageLane(manage)) => manage,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_lane_is_listed_from_the_ledger_and_its_operations_name_the_revision_shown() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![
            summary("l1", "attached", 3),
            summary("l2", "summary", 5),
        ]),
    );
    screen.get_by_label("objective l1");
    screen.get_by_label("objective l2");

    // A collapsed row says its policy as a pill. An expanded one offers the choice, the
    // policy held as the selected side.
    screen.get_by_label("lane · attached");
    screen.get_by_label("lane · summary");
    for (id, policy, revision) in [("l1", "attached", 3), ("l2", "summary", 5)] {
        screen
            .get_by_role_and_label(Role::Button, &format!("objective {id}"))
            .click();
        let read = asked(&mut screen);
        let detail = query_reply(
            json!({"type": "lanes", "payload": {"type": "lane", "payload": {
            "summary": summary(id, policy, revision),
            "delivery": {"held": false, "pending_count": 0}, "attention": []}}}),
        );
        answer(&mut screen, read[0].tag, detail);
    }
    let selected = |screen: &egui_kittest::Harness<'static, Screen>, name: &str| -> Vec<bool> {
        screen
            .get_all_by_label(name)
            .map(|node| node.accesskit_node().toggled() == Some(egui::accesskit::Toggled::True))
            .collect()
    };
    assert_eq!(
        selected(&screen, "Report milestones (attached)"),
        [true, false]
    );
    assert_eq!(
        selected(&screen, "Report completion only (summary)"),
        [false, true]
    );

    // Choosing the policy a lane already has sends nothing.
    screen
        .get_all_by_label("Report milestones (attached)")
        .next()
        .expect("the first row's choice")
        .click();
    screen.run();
    assert!(
        !asked(&mut screen)
            .iter()
            .any(|a| matches!(a.request, FeatureRequest::Command(_)))
    );

    screen
        .get_all_by_label("Report completion only (summary)")
        .next()
        .expect("the first row's choice")
        .click();
    let policy = asked(&mut screen);
    assert_eq!(
        policy
            .iter()
            .filter(|a| matches!(a.request, FeatureRequest::Command(_)))
            .count(),
        1
    );
    let manage = manage_of(&policy[0]);
    assert_eq!(manage.request.lane_id.as_str(), "l1");
    assert_eq!(manage.request.expected_management_revision, Revision(3));
    assert!(matches!(
        manage.request.action,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary
        }
    ));

    // A refusal for an older revision is shown as it is; the lane is read again.
    answer(
        &mut screen,
        policy[0].tag,
        FeatureReply::Command(Err(FeatureError::new("stale_management_revision"))),
    );
    screen.get_by_label("Lane policy: stale_management_revision");
    assert!(
        asked(&mut screen)
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_list(q)))
    );
}

// Given: a pane 440 wide and a lane whose objective is far longer than a line
// When: its row is drawn
// Then: the objective wraps in the room the three actions leave, the actions stay in the row
//       and do not overlap each other or the objective, and the policy choice is whole
#[test]
fn a_long_objective_wraps_beside_the_row_actions_in_a_narrow_pane() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(440.0, 600.0));
    let first = asked(&mut screen);
    let mut long = summary("l1", "attached", 3);
    let objective =
        "Migrate every settings page to the new form and keep the old routes working ".repeat(4);
    long["objective_preview"] = json!(objective.trim());
    answer(&mut screen, tag_of(&first, is_list), lanes(vec![long]));
    screen.run_steps(4);
    let actions: Vec<egui::Rect> = ["Detach lane", "Close by human decision…", "Discard…"]
        .into_iter()
        .map(|name| screen.get_by_label(name).rect())
        .collect();
    let title = screen
        .get_by_role_and_label(Role::Button, objective.trim())
        .rect();
    screen
        .get_by_role_and_label(Role::Button, objective.trim())
        .click();
    let read = asked(&mut screen);
    answer(&mut screen, read[0].tag, detail("l1", false, 3));
    screen.run_steps(4);
    let choices: Vec<egui::Rect> = [
        "Report milestones (attached)",
        "Report completion only (summary)",
    ]
    .into_iter()
    .map(|name| screen.get_by_label(name).rect())
    .collect();
    for (index, rect) in actions.iter().enumerate() {
        assert!(rect.width() > 0.0 && rect.right() <= 440.0, "{rect:?}");
        assert!(
            !rect.intersects(title),
            "{rect:?} overlaps the objective {title:?}"
        );
        for other in &actions[index + 1..] {
            assert!(!rect.intersects(*other), "{rect:?} overlaps {other:?}");
        }
    }
    assert!(
        title.height() > 2.0 * actions[0].height(),
        "the objective wraps: {title:?}"
    );
    for rect in &choices {
        assert!(rect.width() > 0.0 && rect.right() <= 440.0, "{rect:?}");
        assert!(
            rect.height() < 2.0 * actions[0].height(),
            "a choice is one line: {rect:?}"
        );
    }
    assert!(!choices[0].intersects(choices[1]));
}

// Given: a lane whose latest Report asks for a person and whose Ready answers the current
//        brief, with nothing of the lane waiting for the person
// When: its row is expanded
// Then: the Report is its number and words with a note that it asks for a person and nothing
//       says `Needs you`, the Ready of the current brief has no warning line, and its note is on
//       the Ready badge's hover
#[test]
fn a_report_that_needs_a_person_has_a_note_and_a_current_ready_has_no_warning_line() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    screen
        .get_by_role_and_label(Role::Button, "objective l1")
        .click();
    let detail_ask = asked(&mut screen);
    let current = query_reply(
        json!({"type": "lanes", "payload": {"type": "lane", "payload": {
        "summary": {
            "lane_id": "l1", "thread_id": "thread-l1", "lead_thread_id": "lead",
            "policy": "attached", "management_revision": "3", "brief_revision": "2",
            "objective_preview": "objective l1", "root_run": "run-lane", "generation": "1",
            "start": "started", "last_activity_at": "1700000000000", "revision": "1",
            "latest_report_status": "ready"},
        "latest_report": {"seq": "4", "status": "ready", "summary": "done", "needs_human": true,
            "management_revision": "3", "brief_revision": "2", "created_at": "1700000000001"},
        "ready": {"report_seq": "4", "brief_revision": "2", "brief_changed_since": false,
            "readiness": "awaiting_close"},
        "delivery": {"held": false, "pending_count": 0},
        "attention": []}}}),
    );
    answer(&mut screen, detail_ask[0].tag, current);
    screen.run();
    screen.get_by_label("#4 done");
    screen.get_by_label("Report asks for a person");
    assert!(screen.query_by_label_contains("Needs you").is_none());
    screen.get_by_label("Review: approved");
    assert!(
        screen
            .query_by_label("Ready is for an older brief")
            .is_none()
    );
    screen.get_by_label("ready (unverified)").hover();
    screen.run_steps(4);
    screen.get_by_label(
        "The lane says its work is done. Nothing has verified it yet.\nThe Ready answers brief revision 2. It does not block a close.",
    );
}

// Given: a managed lane in the list / When: its close and discard icons are hovered
// Then: they keep their old button names and say that closing only records an end
#[test]
fn the_close_and_discard_icons_keep_their_names_and_say_what_closing_does_not_do() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    for name in ["Close by human decision…", "Discard…"] {
        assert!(screen.query_by_label_contains(close::MEANING).is_none());
        screen.get_by_label(name).hover();
        screen.run_steps(4);
        screen.get_by_label(&format!("{name} — {}", close::MEANING));
        screen.get_by_label("objective l1").hover();
        screen.run_steps(4);
    }
}

// Given: an opened lane / When: its detail is drawn
// Then: the heading is the objective, the routing is a short line whose full sentence is only
//       on hover of the line or of its ⓘ, and the revisions are on hover of the heading
#[test]
fn the_detail_names_the_lane_by_its_objective_and_explains_routing_on_hover() {
    const ROUTING: &str = "Questions go to the lead first, which answers them or passes them to you. Questions, ready and failed reports are saved for the lead and wake it once it has finished.";
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    screen
        .get_by_role_and_label(Role::Button, "objective l1")
        .click();
    let detail_ask = asked(&mut screen);
    answer(&mut screen, detail_ask[0].tag, detail("l1", false, 3));
    screen.run();
    screen.get_by_role_and_label(Role::Label, "objective l1");
    screen.get_by_label("Questions → lead first");
    assert!(screen.query_by_label(ROUTING).is_none());
    screen.get_by_label("About lane routing").hover();
    screen.run_steps(4);
    screen.get_by_label(ROUTING);
    screen
        .get_by_role_and_label(Role::Label, "objective l1")
        .hover();
    screen.run_steps(4);
    screen.get_by_label("l1 · management revision 3 · brief revision 2 · generation 1");
    assert!(
        screen
            .query_by_label_contains(
                "The Ready answers brief revision 1, and the brief was revised"
            )
            .is_none()
    );
}

#[test]
fn a_detach_then_a_reattach_waits_for_the_family_and_the_lead_root_run() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_roots),
        roots(vec!["run-old", "run-lead"]),
    );
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    answer(&mut screen, tag_of(&first, is_detached_list), lanes(vec![]));
    screen.get_by_label("Detach lane").click();
    let detach = asked(&mut screen);
    let manage = manage_of(&detach[0]);
    assert!(matches!(
        manage.request.action,
        LaneManagementAction::Detach
    ));
    assert_eq!(manage.request.expected_management_revision, Revision(3));

    answer(&mut screen, detach[0].tag, ok_command());
    let refreshed = asked(&mut screen);
    answer(&mut screen, tag_of(&refreshed, is_list), lanes(vec![]));
    answer(
        &mut screen,
        tag_of(&refreshed, is_roots),
        roots(vec!["run-old", "run-lead"]),
    );
    // The detached lane is offered because the core lists it, not because this window
    // remembers detaching it.
    answer(
        &mut screen,
        tag_of(&refreshed, is_detached_list),
        lanes(vec![summary("l1", "detached", 4)]),
    );

    unfold(&mut screen, "Detached lanes · 1");
    screen.get_by_label("Reattach").click();
    let asks = asked(&mut screen);
    let state_tag = tag_of(&asks, |q| {
        matches!(q, Query::Lanes(LanesQuery::GetLaneManagement { .. }))
    });
    // Nothing is sent until both answers are in.
    assert!(
        !asks
            .iter()
            .any(|a| matches!(a.request, FeatureRequest::Command(_)))
    );
    answer(
        &mut screen,
        tag_of(&asks, is_roots),
        roots(vec!["run-old", "run-lead"]),
    );
    assert!(asked(&mut screen).is_empty());
    answer(
        &mut screen,
        state_tag,
        query_reply(
            json!({"type": "lanes", "payload": {"type": "lane_management", "payload": {
            "lane_id": "l1", "thread_id": "thread-l1", "lead_thread_id": null,
            "policy": "detached", "management_revision": "4",
            "detached_since_management_revision": "4"}}}),
        ),
    );
    let reattach = asked(&mut screen);
    let manage = manage_of(&reattach[0]);
    assert_eq!(manage.request.expected_management_revision, Revision(4));
    let LaneManagementAction::Reattach {
        lead_thread_id,
        expected_lead_root_run_id,
    } = &manage.request.action
    else {
        panic!("a reattach was expected");
    };
    assert_eq!(lead_thread_id.as_str(), "lead");
    assert_eq!(expected_lead_root_run_id.as_str(), "run-lead");
}

#[test]
fn a_detached_lane_is_found_again_after_switching_threads_and_after_a_reconnect() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(&mut screen, tag_of(&first, is_list), lanes(vec![]));
    answer(
        &mut screen,
        tag_of(&first, is_detached_list),
        lanes(vec![summary("l1", "detached", 4)]),
    );
    unfold(&mut screen, "Detached lanes · 1");
    screen.get_by_label("Detached: objective l1");

    // Another thread shows none of it, and the lead shows it again once it is selected.
    screen.state_mut().selection.thread = Some(ThreadId::new("other").unwrap());
    let other = asked(&mut screen);
    assert!(
        other
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_detached_list(q)))
    );
    assert!(screen.query_by_label("Detached: objective l1").is_none());
    screen.state_mut().selection.thread = Some(ThreadId::new("lead").unwrap());
    let back = asked(&mut screen);
    answer(&mut screen, tag_of(&back, is_list), lanes(vec![]));
    answer(
        &mut screen,
        tag_of(&back, is_detached_list),
        lanes(vec![summary("l1", "detached", 4)]),
    );
    screen.get_by_label("Detached: objective l1");

    // A new connection starts from nothing and asks the core again.
    screen.state_mut().feature.reset();
    let reconnected = asked(&mut screen);
    assert!(screen.query_by_label("Detached: objective l1").is_none());
    answer(&mut screen, tag_of(&reconnected, is_list), lanes(vec![]));
    answer(
        &mut screen,
        tag_of(&reconnected, is_detached_list),
        lanes(vec![summary("l1", "detached", 4)]),
    );
    screen.get_by_label("Detached: objective l1");
}

#[test]
fn detached_lanes_past_the_first_page_are_loaded_with_the_cursor_and_can_be_reattached() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_roots),
        roots(vec!["run-lead"]),
    );
    answer(&mut screen, tag_of(&first, is_list), lanes(vec![]));
    answer(
        &mut screen,
        tag_of(&first, is_detached_list),
        lanes_then(vec![summary("l1", "detached", 4)], "page-2"),
    );
    unfold(&mut screen, "Detached lanes · 1 shown");
    screen.get_by_label("Detached: objective l1");
    assert!(screen.query_by_label("Detached: objective l51").is_none());

    // The end of the shown lanes is in view: the next page is asked for by itself, with the
    // cursor the core returned.
    let more = asked(&mut screen);
    let tag = tag_of(&more, is_detached_list);
    let cursor = more
        .iter()
        .find_map(|a| match &a.request {
            FeatureRequest::Query(Query::Lanes(LanesQuery::ListLanes(list))) if list.detached => {
                Some(list.page.cursor.clone())
            }
            _ => None,
        })
        .expect("a detached list was asked for");
    assert_eq!(
        cursor.map(|c| c.as_str().to_owned()).as_deref(),
        Some("page-2")
    );
    answer(&mut screen, tag, lanes(vec![summary("l51", "detached", 9)]));
    // The first page stays and the lane behind the page boundary is shown and reattachable.
    screen.get_by_label("Detached: objective l1");
    screen.get_by_label("Detached: objective l51");
    screen.get_by_label("End of list");
    screen.get_by_label_contains("objective l51");
    let reattach_l51 = screen
        .get_all_by_label("Reattach")
        .nth(1)
        .expect("a reattach button for the second lane");
    reattach_l51.click();
    let asked_for = asked(&mut screen);
    let manage_lane = asked_for
        .iter()
        .find_map(|a| match &a.request {
            FeatureRequest::Query(Query::Lanes(LanesQuery::GetLaneManagement { lane_id })) => {
                Some(lane_id.as_str().to_owned())
            }
            _ => None,
        })
        .expect("the management state of the chosen lane is asked for");
    assert_eq!(manage_lane, "l51");
}

#[test]
fn a_reattach_to_another_lead_from_another_client_refreshes_the_detached_rows_and_cursor() {
    let moved_to_b = |also_for: Vec<&str>| {
        UiEvent::Lanes(LanesEvent::LaneChanged {
            lane: serde_json::from_value(
                json!({"lane_id": "l1", "thread_id": "thread-l1", "lead_thread_id": "lead-b",
                    "policy": "attached", "management_revision": "9", "brief_revision": "2",
                    "objective_preview": "objective l1", "generation": "1",
                    "start": "started", "last_activity_at": "1", "revision": "1"}),
            )
            .unwrap(),
            also_for: also_for
                .into_iter()
                .map(|t| ThreadId::new(t).unwrap())
                .collect(),
        })
    };
    // Whether the event names this thread, or only the lane it already shows, the rows and
    // the page cursor are read again.
    for also_for in [vec!["lead"], vec![]] {
        let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
        let first = asked(&mut screen);
        answer(&mut screen, tag_of(&first, is_list), lanes(vec![]));
        answer(
            &mut screen,
            tag_of(&first, is_detached_list),
            lanes(vec![summary("l1", "detached", 4)]),
        );
        unfold(&mut screen, "Detached lanes · 1");
        screen.get_by_label("Detached: objective l1");

        screen.state_mut().feature.event(&moved_to_b(also_for));
        let again = asked(&mut screen);
        let tag = tag_of(&again, is_detached_list);
        answer(
            &mut screen,
            tag,
            lanes_then(vec![summary("l2", "detached", 5)], "page-9"),
        );
        assert!(
            screen.query_by_label("Detached: objective l1").is_none(),
            "the lane that moved to another lead is gone"
        );
        screen.get_by_label("Detached: objective l2");
        let more = asked(&mut screen);
        let cursor = more
            .iter()
            .find_map(|a| match &a.request {
                FeatureRequest::Query(Query::Lanes(LanesQuery::ListLanes(list)))
                    if list.detached =>
                {
                    Some(list.page.cursor.clone())
                }
                _ => None,
            })
            .expect("a detached list was asked for");
        assert_eq!(
            cursor.map(|c| c.as_str().to_owned()).as_deref(),
            Some("page-9"),
            "the cursor is the one of the page read after the move"
        );
    }
}

#[test]
fn held_notices_are_resumed_for_the_current_lead_root_and_revision_only() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_roots),
        roots(vec!["run-lead"]),
    );
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    screen.get_by_label("objective l1").click();
    let detail_ask = asked(&mut screen);
    let Query::Lanes(LanesQuery::GetLane { lane_id }) = query_of(&detail_ask[0]) else {
        panic!("a lane detail was expected");
    };
    assert_eq!(lane_id.as_str(), "l1");
    answer(&mut screen, detail_ask[0].tag, detail("l1", true, 3));
    // The lead's stop is a short line; the full sentence is on hover.
    screen.get_by_label("Lead stopped · 2 held").hover();
    screen.run_steps(4);
    screen
        .get_by_label("The lead was stopped: 2 notice(s) are held, not lost, and it is not woken.");
    screen.get_by_label("Ready is for an older brief").hover();
    screen.run_steps(4);
    screen.get_by_label(
        "The Ready answers brief revision 1, and the brief was revised after it. It does not block a close.",
    );

    screen.get_by_label("Resume notifications").click();
    let sent = asked(&mut screen);
    let Command::Lanes(LanesCommand::ResumeLaneDeliveries(resume)) = command_of(&sent[0]) else {
        panic!("a resume was expected");
    };
    assert_eq!(resume.lane_id.as_str(), "l1");
    assert_eq!(resume.lead_thread_id.as_str(), "lead");
    assert_eq!(resume.expected_lead_root_run_id.as_str(), "run-lead");
    assert_eq!(resume.expected_management_revision, Revision(3));
}

#[test]
fn an_answer_for_another_lead_or_lane_is_dropped_and_events_of_other_leads_are_ignored() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    let list_tag = tag_of(&first, is_list);
    screen.state_mut().selection.thread = Some(ThreadId::new("other").unwrap());
    let other = asked(&mut screen);
    assert!(!other.is_empty());
    answer(
        &mut screen,
        list_tag,
        lanes(vec![summary("l1", "attached", 3)]),
    );
    assert!(screen.query_by_label("objective l1").is_none());

    let event = |lead: &str, lane: &str| {
        UiEvent::Lanes(LanesEvent::LaneChanged {
            lane: serde_json::from_value(
                json!({"lane_id": lane, "thread_id": "x", "lead_thread_id": lead,
                    "policy": "attached", "management_revision": "9", "brief_revision": "1",
                    "objective_preview": "o", "generation": "0", "start": "not_started",
                    "last_activity_at": "1", "revision": "1"}),
            )
            .unwrap(),
            also_for: vec![],
        })
    };
    screen.state_mut().feature.event(&event("lead", "l9"));
    assert!(asked(&mut screen).is_empty());
    screen.state_mut().feature.event(&event("other", "l9"));
    // One list read at a time, and the one in flight was sent before the lane joined: it is
    // answered first, not applied, and read again.
    assert!(
        !asked(&mut screen)
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_list(q)))
    );
    answer(
        &mut screen,
        tag_of(&other, is_list),
        lanes(vec![summary("l2", "attached", 3)]),
    );
    assert!(screen.query_by_label("objective l2").is_none());
    assert!(
        asked(&mut screen)
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_list(q)))
    );
}

fn preview(management: u64, request: u64, ready_brief: u64) -> FeatureReply {
    preview_showing(management, request, ready_brief, 2, true)
}

/// [`preview`] with `questions` open, and a run of the lane that works or not.
fn preview_showing(
    management: u64,
    request: u64,
    ready_brief: u64,
    questions: u32,
    running: bool,
) -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lane_close_preview", "payload": {
        "lane_id": "l1", "thread_id": "thread-l1", "objective": "the whole objective",
        "acceptance_criteria": ["it builds"], "brief_revision": "2",
        "management_revision": management.to_string(), "request_revision": request.to_string(),
        "ready": {"report_seq": "4", "brief_revision": ready_brief.to_string(),
            "summary": "all done", "artifact_refs": ["https://example.test/pull/1"],
            "artifact_ref_count": 3},
        "open_question_count": questions, "running": running}}}),
    )
}

fn closed(kind: &str, already: bool) -> FeatureReply {
    FeatureReply::Command(Ok(serde_json::from_value(
        json!({"disposition": "accepted", "result": {"type": "lanes", "payload": {
            "type": "closed", "payload": {"lane_id": "l1", "close_id": "close-1", "kind": kind,
            "ready_seq": "4", "management_revision": "7", "request_revision": "9",
            "already_closed": already}}}}),
    )
    .expect("a close reply")))
}

fn close_of(action: &FeatureAction) -> &workbench_protocol::lane_management::CloseLane {
    match command_of(action) {
        Command::Lanes(LanesCommand::CloseLane(close)) => close,
        other => panic!("{other:?}"),
    }
}

fn is_preview(query: &Query) -> bool {
    matches!(query, Query::Lanes(LanesQuery::GetLaneClosePreview { .. }))
}

const DIALOG_WINDOW: egui::Vec2 = egui::vec2(1024.0, 768.0);

fn type_reason(
    screen: &mut egui_kittest::Harness<
        'static,
        crate::core_client::features::execution::tests::Screen,
    >,
    text: &str,
) {
    screen.get_by_role(Role::TextInput).focus();
    screen.run_steps(4);
    screen.get_by_role(Role::TextInput).type_text(text);
    screen.run_steps(4);
}

fn disabled(
    screen: &egui_kittest::Harness<'static, crate::core_client::features::execution::tests::Screen>,
    label: &str,
) -> bool {
    screen
        .get_by_role_and_label(Role::Button, label)
        .accesskit_node()
        .is_disabled()
}

/// A screen with lane `l1` listed and its close dialog open on the preview `reply`.
fn with_close_dialog(
    button: &str,
    reply: FeatureReply,
) -> egui_kittest::Harness<'static, crate::core_client::features::execution::tests::Screen> {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.set_size(DIALOG_WINDOW);
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    screen.get_by_label(button).click();
    let read = asked(&mut screen);
    let tag = tag_of(&read, is_preview);
    answer(&mut screen, tag, reply);
    screen
}

#[test]
fn a_close_reads_the_preview_and_sends_the_revisions_it_named_once() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.set_size(DIALOG_WINDOW);
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    screen.get_by_label("Close by human decision…").click();
    let read = asked(&mut screen);
    let Query::Lanes(LanesQuery::GetLaneClosePreview { lane_id }) = query_of(&read[0]) else {
        panic!("the close preview was expected");
    };
    assert_eq!(lane_id.as_str(), "l1");
    // Until the preview is read nothing can be confirmed.
    assert!(disabled(&screen, "Close lane"));
    // The Ready was for brief revision 1; the lane is at 2.
    answer(&mut screen, read[0].tag, preview(7, 9, 1));

    screen.get_by_label(close::MEANING);
    screen.get_by_label(close::REMAINS);
    screen.get_by_label(close::RUNNING_WARNING);
    screen.get_by_label(close::OLDER_BRIEF_WARNING);
    screen.get_by_label("2 questions from this lane are still unanswered. They stay open.");
    screen.get_by_label("Latest Ready (#4), for an earlier brief");
    screen.get_by_label("Evidence: 3 reference(s), no fixed artifact revision.");
    // The references are folded, the listed one and how many more are behind the header.
    screen.get_by_label("Artifact references (3)").hover();
    screen.run_steps(2);
    screen.get_by_label("Artifact references (3)").click();
    screen.run_steps(2);
    screen.get_by_label("https://example.test/pull/1");
    screen.get_by_label("… and 2 more");
    // The core sends no review state or pull request facts: no line claims either.
    assert!(screen.query_by_label_contains("Review:").is_none());
    assert!(screen.query_by_label_contains("Pull request:").is_none());

    // A reason is required before anything can be sent.
    assert!(disabled(&screen, "Close lane"));
    type_reason(&mut screen, "  done by hand  ");
    assert!(!disabled(&screen, "Close lane"));
    let sent = confirm(&mut screen, "Close lane", preview(7, 9, 1));
    assert_eq!(sent.len(), 1);
    let close = close_of(&sent[0]);
    assert_eq!(close.lane_id.as_str(), "l1");
    assert_eq!(
        close.kind,
        workbench_protocol::lane_management::HumanLaneCloseKind::Complete
    );
    // The revisions are the preview's (7 and 9), not the listed row's (3).
    assert_eq!(close.expected_management_revision, Revision(7));
    assert_eq!(close.expected_request_revision, Revision(9));
    assert_eq!(close.ready_seq.map(|seq| seq.0), Some(4));
    assert_eq!(close.note, "done by hand");

    // While the request is out, confirming again sends nothing.
    assert!(disabled(&screen, "Close lane"));
    screen.get_by_label("Close lane").click();
    assert!(asked(&mut screen).is_empty());

    // The answer names the record's kind, and the lane is read again.
    answer(&mut screen, sent[0].tag, closed("human_closed", false));
    screen.get_by_label(
        "Lane ended: completed by human decision (unverified). No run was stopped and nothing was deleted.",
    );
    assert!(screen.query_by_label("Close lane (unverified)").is_none());
    assert!(
        asked(&mut screen)
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_list(q)))
    );
}

#[test]
fn a_discard_is_sent_as_a_discard_and_an_already_closed_answer_says_so() {
    let mut screen = with_close_dialog("Discard…", preview(3, 5, 2));
    screen.get_by_role_and_label(Role::Button, "Discard lane");
    // No claim of completion: the Ready warning belongs to closing as done.
    assert!(screen.query_by_label(close::NO_READY_WARNING).is_none());
    assert!(screen.query_by_label(close::OLDER_BRIEF_WARNING).is_none());
    type_reason(&mut screen, "not needed");
    let sent = confirm(&mut screen, "Discard lane", preview(3, 5, 2));
    assert_eq!(
        close_of(&sent[0]).kind,
        workbench_protocol::lane_management::HumanLaneCloseKind::Discard
    );
    answer(&mut screen, sent[0].tag, closed("discarded", true));
    screen.get_by_label("The lane was already ended (discarded); nothing was recorded.");
}

fn previews_asked(asked: &[FeatureAction]) -> Vec<u64> {
    asked
        .iter()
        .filter(|a| matches!(&a.request, FeatureRequest::Query(q) if is_preview(q)))
        .map(|a| a.tag)
        .collect()
}

/// Presses `button` of the dialog and answers the read made before anything is sent with `reply`:
/// what is asked for then.
fn confirm(
    screen: &mut egui_kittest::Harness<
        'static,
        crate::core_client::features::execution::tests::Screen,
    >,
    button: &str,
    reply: FeatureReply,
) -> Vec<FeatureAction> {
    let read = press(screen, button);
    answer(screen, read, reply);
    asked(screen)
}

/// Presses `button` of the dialog: the one thing asked for is the lane, read once more.
fn press(
    screen: &mut egui_kittest::Harness<
        'static,
        crate::core_client::features::execution::tests::Screen,
    >,
    button: &str,
) -> u64 {
    screen.get_by_role_and_label(Role::Button, button).click();
    let first = asked(screen);
    assert_eq!(commands_asked(&first), 0);
    let read = previews_asked(&first);
    assert_eq!(read.len(), 1);
    read[0]
}

fn commands_asked(asked: &[FeatureAction]) -> usize {
    asked
        .iter()
        .filter(|a| matches!(a.request, FeatureRequest::Command(_)))
        .count()
}

/// The core's notice that lane `l1` is at `management`.
fn lane_moved(management: u64) -> UiEvent {
    UiEvent::Lanes(LanesEvent::LaneChanged {
        lane: serde_json::from_value(summary("l1", "attached", management)).unwrap(),
        also_for: vec![],
    })
}

// Given: a close the ledger refused because the lane had moved
// When: the refusal arrives
// Then: the lane is read again without a press and the close is not sent again; the new state
//       can be confirmed only once the person says they read it, and with its own revisions
#[test]
fn a_stale_refusal_reads_the_lane_again_and_the_new_state_has_to_be_read_first() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    assert!(screen.query_by_label("Reload").is_none());
    type_reason(&mut screen, "done");
    let sent = confirm(&mut screen, "Close lane", preview(3, 5, 2));
    let mut refusal = FeatureError::new("stale_request");
    refusal.code = Some(workbench_protocol::errors::ErrorCode::StaleRevision);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(refusal)),
    );
    screen.get_by_label(STALE_NOTICE);
    let after = asked(&mut screen);
    assert_eq!(commands_asked(&after), 0);
    let read = previews_asked(&after);
    assert_eq!(read.len(), 1);
    assert!(disabled(&screen, "Close lane"));

    answer(&mut screen, read[0], preview(4, 6, 2));
    screen.run_steps(4);
    screen.get_by_label(CHANGED_WARNING);
    assert!(
        disabled(&screen, "Close lane"),
        "not read by the person yet"
    );
    screen.get_by_label("Close lane").click();
    assert_eq!(commands_asked(&asked(&mut screen)), 0);

    screen.get_by_label(CHANGED_ACKNOWLEDGE).click();
    screen.run_steps(4);
    assert!(screen.query_by_label(CHANGED_WARNING).is_none());
    let again = confirm(&mut screen, "Close lane", preview(4, 6, 2));
    let close = close_of(&again[0]);
    assert_eq!(close.expected_management_revision, Revision(4));
    assert_eq!(close.expected_request_revision, Revision(6));
    assert_eq!(close.note, "done", "what was typed is kept");
}

#[test]
fn a_lost_answer_is_not_a_success_and_the_ledger_is_read_again() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    type_reason(&mut screen, "done");
    let sent = confirm(&mut screen, "Close lane", preview(3, 5, 2));
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    screen.get_by_label(
        "The outcome is unknown. It is not taken as recorded; the ledger is read again.",
    );
    let reread = asked(&mut screen);
    assert!(
        reread
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_preview(q)))
    );
    assert!(
        !reread
            .iter()
            .any(|a| matches!(a.request, FeatureRequest::Command(_)))
    );
    answer(&mut screen, tag_of(&reread, is_preview), preview(3, 5, 2));
    // The first request may still resolve: a second one is not offered meanwhile.
    assert!(disabled(&screen, "Close lane"));
    // The same tag later answers with what the core resolved.
    answer(&mut screen, sent[0].tag, closed("human_closed", false));
    assert!(screen.query_by_label("Close lane (unverified)").is_none());
}

#[test]
fn cancel_sends_nothing_and_a_reason_over_two_kib_cannot_be_sent() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    type_reason(&mut screen, &"x".repeat(2049));
    screen.get_by_label("The reason is too long.");
    assert!(disabled(&screen, "Close lane"));
    screen.get_by_label("Cancel").click();
    let after = asked(&mut screen);
    assert!(
        !after
            .iter()
            .any(|a| matches!(a.request, FeatureRequest::Command(_)))
    );
    assert!(screen.query_by_label("Close lane (unverified)").is_none());
}

#[test]
fn a_standing_close_is_a_badge_not_something_to_record_again_and_detached_lanes_have_no_button() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    let mut closed_lane = summary("l1", "attached", 3);
    closed_lane["current_close"] = json!({"close_id": "close-1", "kind": "human_closed"});
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![closed_lane]),
    );
    answer(
        &mut screen,
        tag_of(&first, is_detached_list),
        lanes(vec![summary("l2", "detached", 4)]),
    );
    screen.get_by_label("Lane close: closed (unverified)");
    // The one row with a button is the managed lane; the detached lane has none.
    assert_eq!(
        screen.get_all_by_label("Close by human decision…").count(),
        1
    );
    assert_eq!(screen.get_all_by_label("Discard…").count(), 1);

    screen.get_by_label("Discard…").click();
    let read = asked(&mut screen);
    let mut standing = json!({"close_id": "close-1", "kind": "human_closed"});
    standing["ready_seq"] = json!("4");
    let reply = query_reply(
        json!({"type": "lanes", "payload": {"type": "lane_close_preview",
        "payload": {"lane_id": "l1", "thread_id": "thread-l1", "objective": "o",
        "acceptance_criteria": [], "brief_revision": "2", "management_revision": "3",
        "request_revision": "5", "open_question_count": 0, "running": false,
        "current_close": standing}}}),
    );
    answer(&mut screen, tag_of(&read, is_preview), reply);
    screen.get_by_label(
        "This lane is already ended (completed by human decision (unverified)). Nothing more to record.",
    );
    type_reason(&mut screen, "again");
    assert!(
        screen
            .get_by_role_and_label(Role::Button, "Discard lane")
            .accesskit_node()
            .is_disabled()
    );
}

// Given: the dialog open on a lane, its reason typed
// When: the core announces changes of the lane, two of them while a read is under way
// Then: the lane is read again once, and once more for what came meanwhile; until the person
//       says they read the state on screen, nothing can be confirmed, and what they said counts
//       for that state only
#[test]
fn a_lane_that_moved_while_the_dialog_is_open_is_read_again_and_confirmed_anew() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    type_reason(&mut screen, "done");
    assert!(!disabled(&screen, "Close lane"));
    screen.state_mut().feature.event(&lane_moved(4));
    screen.run_steps(2);
    screen.get_by_label(crate::panes::lane_widgets::STALE_BLOCKER);
    assert!(disabled(&screen, "Close lane"));
    screen.get_by_label("the whole objective");
    let read = previews_asked(&asked(&mut screen));
    assert_eq!(read.len(), 1);

    screen.state_mut().feature.event(&lane_moved(5));
    screen.state_mut().feature.event(&lane_moved(6));
    assert!(previews_asked(&asked(&mut screen)).is_empty());
    answer(&mut screen, read[0], preview(4, 5, 2));
    let read = previews_asked(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    // What came is known to be outdated as well, so it is not offered to be decided on.
    screen.get_by_label(crate::panes::lane_widgets::STALE_BLOCKER);
    assert!(screen.query_by_label(CHANGED_ACKNOWLEDGE).is_none());
    assert!(disabled(&screen, "Close lane"));
    answer(&mut screen, read[0], preview(6, 5, 2));
    screen.run_steps(2);
    screen.get_by_label(CHANGED_WARNING);
    assert!(disabled(&screen, "Close lane"));
    assert!(previews_asked(&asked(&mut screen)).is_empty());

    screen.get_by_label(CHANGED_ACKNOWLEDGE).click();
    screen.run_steps(2);
    let sent = confirm(&mut screen, "Close lane", preview(6, 5, 2));
    assert_eq!(close_of(&sent[0]).expected_management_revision, Revision(6));
}

/// Hands `event` to the feature the way the core's events reach it: only what it listens to.
fn announce(
    screen: &mut egui_kittest::Harness<
        'static,
        crate::core_client::features::execution::tests::Screen,
    >,
    event: &UiEvent,
) {
    let feature = &mut screen.state_mut().feature;
    assert!(feature.listens_to(event.namespace()), "{event:?}");
    feature.event(event);
    screen.run_steps(2);
}

/// A question of `run`, a run of `thread` under `root`, for the user to answer.
fn question_asked(run: &str, thread: &str, root: &str) -> UiEvent {
    UiEvent::Questions(QuestionsEvent::QuestionChanged {
        question: serde_json::from_value(json!({
            "id": format!("q-{run}"),
            "requester": {"run": run, "thread": thread, "root_run": root},
            "target": {"type": "user"},
            "management_revision": "1", "routing_revision": "1", "blocking": true,
            "group": {"id": "qgroup-1", "title": "t", "index": 0, "size": 1},
            "heading": "h", "body": "b", "options": [], "revision": "1", "sequence": "1",
            "raised_by": {"actor": "agent", "agent_run_id": run, "surface": "none"},
        }))
        .unwrap(),
    })
}

fn run_changed(run: &str, thread: &str, phase: &str) -> UiEvent {
    UiEvent::Execution(ExecutionEvent::RunChanged {
        run: serde_json::from_value(json!({"id": run, "thread": thread, "role": "worker",
            "phase": phase, "revision": "1"}))
        .unwrap(),
    })
}

// Given: the dialog open on a lane, its reason typed
// When: runs of the lane ask questions, which moves no revision of the lane, the second while
//       the lane is read again for the first; a run of another lane asks one too
// Then: from the first question on nothing can be confirmed; the lane is read once for it and
//       once more for the second, and the new count has to be read before the close is sent
#[test]
fn a_new_question_of_a_lanes_run_alone_has_the_lane_read_again_and_confirmed_anew() {
    let mut screen = with_close_dialog(
        "Close by human decision…",
        preview_showing(3, 5, 2, 2, true),
    );
    type_reason(&mut screen, "done");
    announce(&mut screen, &question_asked("run-x", "thread-l2", "run-y"));
    assert!(previews_asked(&asked(&mut screen)).is_empty());
    assert!(!disabled(&screen, "Close lane"));

    announce(
        &mut screen,
        &question_asked("run-child", "thread-l1", "run-lane"),
    );
    assert!(disabled(&screen, "Close lane"));
    screen.get_by_label("Close lane").click();
    let sent = asked(&mut screen);
    assert_eq!(commands_asked(&sent), 0);
    let read = previews_asked(&sent);
    assert_eq!(read.len(), 1);
    announce(
        &mut screen,
        &question_asked("run-child-2", "thread-l1", "run-lane"),
    );
    assert!(previews_asked(&asked(&mut screen)).is_empty());

    answer(&mut screen, read[0], preview_showing(3, 5, 2, 3, true));
    assert!(disabled(&screen, "Close lane"));
    let read = previews_asked(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    answer(&mut screen, read[0], preview_showing(3, 5, 2, 4, true));
    screen.run_steps(2);
    screen.get_by_label("4 questions from this lane are still unanswered. They stay open.");
    screen.get_by_label(CHANGED_WARNING);
    assert!(disabled(&screen, "Close lane"));
    assert!(previews_asked(&asked(&mut screen)).is_empty());

    screen.get_by_label(CHANGED_ACKNOWLEDGE).click();
    screen.run_steps(2);
    let sent = confirm(&mut screen, "Close lane", preview_showing(3, 5, 2, 4, true));
    assert_eq!(commands_asked(&sent), 1);
    assert_eq!(close_of(&sent[0]).expected_management_revision, Revision(3));
}

/// [`tool_committed`] of a call that failed.
fn tool_failed(thread: &str, tool: &str) -> UiEvent {
    let mut event = tool_committed(thread, tool);
    if let UiEvent::Conversation(ConversationEvent::MessageCommitted { message }) = &mut event {
        message.tool.as_mut().unwrap().status = workbench_protocol::views::ToolCallStatus::Failed;
    }
    event
}

// Given: the dialog open on a lane, its reason typed
// When: a child run of the lane asks its parent, which the core announces as no question because
//       it is not for the user: the committed row of the call is all that is told. Later the
//       parent and the lead answer, and an answer fails. Rows of other tools, and of runs that
//       are not the lane's or its lead's, come before
// Then: each such row has the lane read once, and only the number of questions being another,
//       nothing can be confirmed before it was read
#[test]
fn a_committed_question_call_alone_has_the_lane_read_again_and_confirmed_anew() {
    let mut screen = with_close_dialog(
        "Close by human decision…",
        preview_showing(3, 5, 2, 2, true),
    );
    type_reason(&mut screen, "done");
    for event in [
        tool_committed("thread-l1", "read"),
        tool_failed("thread-l1", "shell"),
        tool_committed("thread-l2", "ask_user"),
        tool_committed("lead", "ask_user"),
        tool_committed("thread-l1", "lane_answer"),
    ] {
        announce(&mut screen, &event);
        assert!(previews_asked(&asked(&mut screen)).is_empty(), "{event:?}");
        assert!(!disabled(&screen, "Close lane"));
    }

    for (event, questions) in [
        (tool_committed("thread-l1", "ask_user"), 3),
        (tool_committed("thread-l1", "answer_subagent_question"), 2),
        (tool_committed("lead", "lane_answer"), 1),
        (tool_failed("thread-l1", "answer_subagent_question"), 0),
    ] {
        announce(&mut screen, &event);
        assert!(disabled(&screen, "Close lane"), "{event:?}");
        screen.get_by_label("Close lane").click();
        let sent = asked(&mut screen);
        assert_eq!(commands_asked(&sent), 0, "{event:?}");
        let read = previews_asked(&sent);
        assert_eq!(read.len(), 1, "{event:?}");
        answer(
            &mut screen,
            read[0],
            preview_showing(3, 5, 2, questions, true),
        );
        screen.run_steps(2);
        screen.get_by_label(CHANGED_WARNING);
        assert!(disabled(&screen, "Close lane"), "{event:?}");
        assert!(previews_asked(&asked(&mut screen)).is_empty(), "{event:?}");
        screen.get_by_label(CHANGED_ACKNOWLEDGE).click();
        screen.run_steps(2);
        assert!(!disabled(&screen, "Close lane"), "{event:?}");
    }
    let sent = confirm(&mut screen, "Close lane", preview_showing(3, 5, 2, 0, true));
    assert_eq!(commands_asked(&sent), 1);
}

/// What opens each confirmation, its button, and what it records.
const ENDINGS: [(
    &str,
    &str,
    workbench_protocol::lane_management::HumanLaneCloseKind,
); 2] = [
    (
        "Close by human decision…",
        "Close lane",
        workbench_protocol::lane_management::HumanLaneCloseKind::Complete,
    ),
    (
        "Discard…",
        "Discard lane",
        workbench_protocol::lane_management::HumanLaneCloseKind::Discard,
    ),
];

// Given: a confirmation that shows two open questions
// When: it is pressed, and the lane read before anything is sent has three at the same revisions
// Then: the close is not sent; the person reads the new count and confirms again, and what is
//       read then has to be that count
#[test]
fn a_question_nothing_told_of_is_found_before_the_close_is_sent() {
    for (open, button, kind) in ENDINGS {
        let mut screen = with_close_dialog(open, preview_showing(3, 5, 2, 2, true));
        type_reason(&mut screen, "done");
        let after = confirm(&mut screen, button, preview_showing(3, 5, 2, 3, true));
        assert!(after.is_empty(), "{button}: {after:?}");
        screen.get_by_label("3 questions from this lane are still unanswered. They stay open.");
        screen.get_by_label(CHANGED_WARNING);
        screen.get_by_label(NOT_SENT_NOTICE);
        assert!(disabled(&screen, button));
        screen.get_by_role_and_label(Role::Button, button).click();
        assert!(asked(&mut screen).is_empty(), "{button}");

        screen.get_by_label(CHANGED_ACKNOWLEDGE).click();
        assert!(asked(&mut screen).is_empty(), "saying so sends nothing");
        let sent = confirm(&mut screen, button, preview_showing(3, 5, 2, 3, true));
        assert_eq!(sent.len(), 1);
        assert_eq!(close_of(&sent[0]).kind, kind);
        assert!(screen.query_by_label(NOT_SENT_NOTICE).is_none());
    }
}

// Given: a confirmation pressed twice, and its reason changed after that
// When: the lane is read as it was shown, and the same answer comes again
// Then: one read is made and one close is sent, with the reason that was confirmed
#[test]
fn a_confirmed_close_is_sent_once_when_the_lane_is_still_as_shown() {
    for (open, button, kind) in ENDINGS {
        let mut screen = with_close_dialog(open, preview(3, 5, 2));
        type_reason(&mut screen, "done");
        let read = press(&mut screen, button);
        screen.get_by_label(CHECKING_BLOCKER);
        assert!(disabled(&screen, button));
        screen.get_by_role_and_label(Role::Button, button).click();
        assert!(asked(&mut screen).is_empty(), "{button}");
        type_reason(&mut screen, " and more");

        answer(&mut screen, read, preview(3, 5, 2));
        answer(&mut screen, read, preview(3, 5, 2));
        let sent = asked(&mut screen);
        assert_eq!(sent.len(), 1, "{button}: {sent:?}");
        assert_eq!(close_of(&sent[0]).kind, kind);
        assert_eq!(close_of(&sent[0]).note, "done");
        assert!(disabled(&screen, button));
        assert!(asked(&mut screen).is_empty(), "{button}");
    }
}

// Given: a read of the lane under way when the confirmation is pressed
// Then: its answer, made before the press, sends nothing; only that of the read made after it does
#[test]
fn a_read_made_before_the_press_does_not_send_the_close() {
    for (open, button, _) in ENDINGS {
        let mut screen = with_close_dialog(open, preview(3, 5, 2));
        type_reason(&mut screen, "done");
        announce(&mut screen, &lane_moved(3));
        let before = previews_asked(&asked(&mut screen));
        assert_eq!(before.len(), 1);
        let after = press(&mut screen, button);
        answer(&mut screen, before[0], preview(3, 5, 2));
        assert!(asked(&mut screen).is_empty(), "{button}");
        answer(&mut screen, after, preview(3, 5, 2));
        assert_eq!(commands_asked(&asked(&mut screen)), 1, "{button}");
    }
}

// Given: a confirmation pressed, and the lane being read before the close is sent
// When: that read fails, a change is announced meanwhile (or after its answer, before the close
//       went out), or the connection is lost or replaced
// Then: the close is never sent by itself: not for the late answer, nor for a read made later
//       that finds the lane as it was. The person can confirm again
#[test]
fn a_confirmed_close_that_could_not_be_checked_is_dropped() {
    type Meanwhile = fn(&mut dyn Feature, u64);
    let cases: [(&str, Meanwhile); 8] = [
        ("the read fails", |feature, read| {
            feature.reply(
                read,
                FeatureReply::Query(Err(FeatureError::new("the ledger is busy"))),
            );
        }),
        ("the lane moves", |feature, _| feature.event(&lane_moved(4))),
        ("the lane is announced as it was", |feature, _| {
            feature.event(&lane_moved(3));
        }),
        ("a question for the user", |feature, _| {
            feature.event(&question_asked("run-child", "thread-l1", "run-lane"));
        }),
        ("a question for the parent", |feature, _| {
            feature.event(&tool_committed("thread-l1", "ask_user"));
        }),
        ("a change after the answer", |feature, read| {
            feature.reply(read, preview(3, 5, 2));
            feature.event(&tool_committed("thread-l1", "ask_user"));
        }),
        ("the connection is lost", |feature, _| {
            feature.disconnected();
        }),
        ("the cut is replaced", |feature, _| feature.reset()),
    ];
    for (open, button, _) in ENDINGS {
        for (case, meanwhile) in cases {
            let mut screen = with_close_dialog(open, preview(3, 5, 2));
            type_reason(&mut screen, "done");
            let read = press(&mut screen, button);
            meanwhile(&mut *screen.state_mut().feature, read);
            answer(&mut screen, read, preview(3, 5, 2));
            screen.get_by_label(NOT_SENT_NOTICE);
            // Whatever is read from now on, by itself or by a press of Try again, says that the
            // lane is as it was.
            for _ in 0..4 {
                if screen.query_by_label("Try again").is_some() {
                    screen.get_by_label("Try again").click();
                }
                let then = asked(&mut screen);
                assert_eq!(commands_asked(&then), 0, "{button}: {case}");
                for tag in previews_asked(&then) {
                    answer(&mut screen, tag, preview(3, 5, 2));
                }
            }
            assert!(!disabled(&screen, button), "{button}: {case}");
            let sent = confirm(&mut screen, button, preview(3, 5, 2));
            assert_eq!(commands_asked(&sent), 1, "{button}: {case}");
        }
    }
}

// Given: a confirmation pressed, and the lane being read before the close is sent
// When: the dialog is cancelled, and opened again for the same lane
// Then: the late answer sends nothing, with the dialog gone or another one in its place
#[test]
fn a_confirmed_close_that_was_cancelled_is_never_sent() {
    for (open, button, _) in ENDINGS {
        let mut screen = with_close_dialog(open, preview(3, 5, 2));
        type_reason(&mut screen, "done");
        let read = press(&mut screen, button);
        screen.get_by_label("Cancel").click();
        screen.run_steps(2);
        answer(&mut screen, read, preview(3, 5, 2));
        assert_eq!(commands_asked(&asked(&mut screen)), 0, "{button}");

        screen.get_by_label(open).click();
        let shown = previews_asked(&asked(&mut screen));
        answer(&mut screen, shown[0], preview(3, 5, 2));
        type_reason(&mut screen, "done");
        let first = press(&mut screen, button);
        screen.get_by_label("Cancel").click();
        screen.run_steps(2);
        screen.get_by_label(open).click();
        let reopened = previews_asked(&asked(&mut screen));
        answer(&mut screen, first, preview(3, 5, 2));
        answer(&mut screen, reopened[0], preview(3, 5, 2));
        assert_eq!(commands_asked(&asked(&mut screen)), 0, "{button}");
    }
}

// Given: the dialog open on a lane whose run works
// When: the core announces the run's requests, then that it stopped working, and the run of
//       another thread
// Then: only the change of what the dialog says has the lane read again, and it is confirmed anew
#[test]
fn a_run_that_starts_or_stops_working_has_the_lane_read_again() {
    let mut screen = with_close_dialog(
        "Close by human decision…",
        preview_showing(3, 5, 2, 0, true),
    );
    type_reason(&mut screen, "done");
    for event in [
        run_changed("run-lane", "thread-l1", "running"),
        run_changed("run-lane", "thread-l1", "waiting_for_approval"),
        run_changed("run-x", "thread-l2", "done"),
    ] {
        announce(&mut screen, &event);
        assert!(previews_asked(&asked(&mut screen)).is_empty(), "{event:?}");
        assert!(!disabled(&screen, "Close lane"));
    }

    announce(&mut screen, &run_changed("run-lane", "thread-l1", "done"));
    let read = previews_asked(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    assert!(disabled(&screen, "Close lane"));
    answer(&mut screen, read[0], preview_showing(3, 5, 2, 0, false));
    screen.run_steps(2);
    screen.get_by_label(CHANGED_WARNING);
    assert!(disabled(&screen, "Close lane"));
}

// Given: a close on its way, and a lane that is read again because it changed
// When: the ledger refuses the close as stale before that read is answered
// Then: no second read is made beside it; one follows its answer
#[test]
fn a_stale_refusal_during_a_read_asks_once_more_after_it() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    type_reason(&mut screen, "done");
    let sent = confirm(&mut screen, "Close lane", preview(3, 5, 2));
    announce(&mut screen, &lane_moved(4));
    let read = previews_asked(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    let mut refusal = FeatureError::new("stale_request");
    refusal.code = Some(workbench_protocol::errors::ErrorCode::StaleRevision);
    answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(refusal)),
    );
    assert!(previews_asked(&asked(&mut screen)).is_empty());
    answer(&mut screen, read[0], preview(4, 6, 2));
    let read = previews_asked(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    answer(&mut screen, read[0], preview(4, 6, 2));
    assert!(previews_asked(&asked(&mut screen)).is_empty());
    screen.get_by_label(CHANGED_WARNING);
}

// Given: the dialog open on a lane
// When: a change is announced that leaves what the dialog shows as it was
// Then: it can be confirmed without a word: the person saw this state
#[test]
fn a_change_that_leaves_the_shown_state_asks_for_nothing() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    type_reason(&mut screen, "done");
    screen.state_mut().feature.event(&lane_moved(3));
    let read = previews_asked(&asked(&mut screen));
    answer(&mut screen, read[0], preview(3, 5, 2));
    assert!(screen.query_by_label(CHANGED_WARNING).is_none());
    assert!(!disabled(&screen, "Close lane"));
}

// Given: a read of the lane that fails
// Then: the dialog says why, is not read again by itself, and offers to try again, only while
//       the failure stands
#[test]
fn a_preview_that_could_not_be_read_can_be_tried_again() {
    let failure = FeatureReply::Query(Err(FeatureError::new("the ledger is busy")));
    let mut screen = with_close_dialog("Close by human decision…", failure);
    assert!(previews_asked(&asked(&mut screen)).is_empty());
    screen.get_by_label("Try again").click();
    let read = previews_asked(&asked(&mut screen));
    assert_eq!(read.len(), 1);
    answer(&mut screen, read[0], preview(3, 5, 2));
    assert!(screen.query_by_label("Try again").is_none());
    type_reason(&mut screen, "done");
    assert!(!disabled(&screen, "Close lane"));
}

fn open_close_dialog(
    screen: &mut egui_kittest::Harness<
        'static,
        crate::core_client::features::execution::tests::Screen,
    >,
) -> u64 {
    screen.get_by_label("Close by human decision…").click();
    let read = asked(screen);
    tag_of(&read, is_preview)
}

#[test]
fn a_late_answer_to_a_close_that_was_sent_never_acts_on_a_later_confirmation() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    type_reason(&mut screen, "done");
    let sent = confirm(&mut screen, "Close lane", preview(3, 5, 2));
    let first = sent[0].tag;
    // The person gives up waiting, and opens the confirmation of the same lane again.
    screen.get_by_label("Cancel").click();
    let again = open_close_dialog(&mut screen);
    answer(&mut screen, again, preview(4, 6, 2));

    // The old close is refused late: the new confirmation shows none of it.
    let mut refusal = FeatureError::new("stale_request");
    refusal.code = Some(workbench_protocol::errors::ErrorCode::StaleRevision);
    answer(&mut screen, first, FeatureReply::Command(Err(refusal)));
    assert!(
        screen
            .query_by_label_contains("nothing was recorded")
            .is_none()
    );
    type_reason(&mut screen, "second");
    assert!(!disabled(&screen, "Close lane"));

    // Had it been recorded instead, the new confirmation is still the one on screen.
    let resent = confirm(&mut screen, "Close lane", preview(4, 6, 2));
    let second = resent
        .iter()
        .find(|a| matches!(a.request, FeatureRequest::Command(_)))
        .expect("the new confirmation is sent");
    assert_eq!(close_of(second).expected_request_revision, Revision(6));
    answer(&mut screen, second.tag, closed("human_closed", false));
    assert!(screen.query_by_label("Close lane (unverified)").is_none());
}

#[test]
fn a_late_close_answer_does_not_finish_the_confirmation_opened_after_it() {
    let mut screen = with_close_dialog("Close by human decision…", preview(3, 5, 2));
    type_reason(&mut screen, "done");
    let first = confirm(&mut screen, "Close lane", preview(3, 5, 2))[0].tag;
    screen.get_by_label("Cancel").click();
    let again = open_close_dialog(&mut screen);
    answer(&mut screen, again, preview(4, 6, 2));
    // The first close was recorded after all: its answer reports it, and the open
    // confirmation stays for the person to decide.
    answer(&mut screen, first, closed("human_closed", false));
    screen.get_by_label("Close lane (unverified)");
}

#[test]
fn a_late_preview_of_an_earlier_opening_is_not_what_a_reopened_dialog_confirms() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    let old_read = open_close_dialog(&mut screen);
    screen.get_by_label("Cancel").click();
    let new_read = open_close_dialog(&mut screen);
    answer(&mut screen, old_read, preview(3, 5, 2));
    // Still waiting for its own reading: nothing can be confirmed yet.
    assert!(
        screen
            .query_by_label_contains("Reading the lane from the ledger")
            .is_some()
    );
    answer(&mut screen, new_read, preview(4, 6, 2));
    type_reason(&mut screen, "done");
    let sent = confirm(&mut screen, "Close lane", preview(4, 6, 2));
    let close = close_of(&sent[0]);
    assert_eq!(close.expected_management_revision, Revision(4));
    assert_eq!(close.expected_request_revision, Revision(6));
}

/// The feature as the dock keeps it while its tab may be hidden: maintained every pass, and
/// drawn only while `visible`.
struct Docked {
    feature: LanesFeature,
    selection: crate::core_client::features::Selection,
    cache: crate::core_client::cache::Cache,
    frame: crate::core_client::features::FeatureFrame,
    visible: bool,
    reads_held: bool,
}

fn docked(
    thread: Option<&str>,
    lane_of: Option<(&str, &str)>,
) -> egui_kittest::Harness<'static, Docked> {
    let mut cache = crate::core_client::cache::Cache::default();
    if let Some((lane_thread, lead)) = lane_of {
        let summary: workbench_protocol::views::ThreadSummary = serde_json::from_value(json!({
            "id": lane_thread, "project": "p", "title": "the lane thread", "state": "idle",
            "lead_thread": lead, "revision": "1", "updated_at": "1"}))
        .unwrap();
        cache.threads.insert(lane_thread.to_owned(), summary);
    }
    let state = Docked {
        feature: LanesFeature::default(),
        selection: crate::core_client::features::Selection {
            project: Some(workbench_protocol::ids::ProjectId::new("p").unwrap()),
            thread: thread.map(|id| ThreadId::new(id).unwrap()),
        },
        cache,
        frame: crate::core_client::features::FeatureFrame::default(),
        visible: false,
        reads_held: false,
    };
    egui_kittest::Harness::builder()
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, screen: &mut Docked| {
                let capabilities = [Capability::Queries, Capability::Commands];
                let view = crate::core_client::features::FeatureView {
                    reads_held: screen.reads_held,
                    connected: true,
                    capabilities: &capabilities,
                    cache: &screen.cache,
                    selection: &screen.selection,
                };
                let mut ctx = FeatureContext {
                    data: &mut crate::core_client::features::data::DataInbox::default(),
                    feature: FeatureId::Lanes,
                    view,
                    frame: &mut screen.frame,
                };
                let visibility = Visibility {
                    available: true,
                    expanded: screen.visible,
                    minimized: false,
                };
                screen.feature.maintain(&mut ctx, visibility);
                if screen.visible {
                    screen.feature.render(ui, &mut ctx);
                }
            },
            state,
        )
}

fn docked_asked(harness: &mut egui_kittest::Harness<'_, Docked>) -> Vec<FeatureAction> {
    harness.run_steps(2);
    std::mem::take(&mut harness.state_mut().frame.actions)
}

fn docked_answer(harness: &mut egui_kittest::Harness<'_, Docked>, tag: u64, reply: FeatureReply) {
    harness.state_mut().feature.reply(tag, reply);
    harness.run_steps(2);
}

fn lane_on_thread(id: &str, thread: &str, revision: u64) -> Value {
    let mut lane = summary(id, "attached", revision);
    lane["thread_id"] = json!(thread);
    lane
}

fn lookups_of(actions: &[FeatureAction]) -> Vec<(String, Option<String>)> {
    actions
        .iter()
        .filter_map(|a| match &a.request {
            FeatureRequest::Query(Query::Lanes(LanesQuery::ListLanes(list))) if !list.detached => {
                Some((
                    list.lead_thread.as_str().to_owned(),
                    list.page.cursor.as_ref().map(|c| c.as_str().to_owned()),
                ))
            }
            _ => None,
        })
        .collect()
}

// Given: the selected thread is a lane of `lead`, and the Lanes tab is hidden
// When: the passes run
// Then: the card's lane is found among the lead's lanes and its detail read, the tab's own
//       lists are not, and a resume pressed on the card names the lane's revision and the
//       lead's current root run
#[test]
fn a_lane_threads_card_is_read_while_the_tab_is_hidden_and_resumes_for_the_lead_root() {
    let mut screen = docked(Some("thread-l1"), Some(("thread-l1", "lead")));
    let first = docked_asked(&mut screen);
    assert_eq!(lookups_of(&first), [("lead".to_owned(), None)]);
    assert!(
        !first
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_detached_list(q))),
        "the hidden tab reads none of its lists"
    );
    assert!(screen.state().feature.card().is_none());
    docked_answer(
        &mut screen,
        tag_of(&first, is_roots),
        roots(vec!["run-lead"]),
    );
    docked_answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![lane_on_thread("l1", "thread-l1", 3)]),
    );
    let read = docked_asked(&mut screen);
    let Query::Lanes(LanesQuery::GetLane { lane_id }) = query_of(&read[0]) else {
        panic!("the lane's detail was expected");
    };
    assert_eq!(lane_id.as_str(), "l1");
    docked_answer(&mut screen, read[0].tag, detail("l1", true, 3));
    {
        let (thread, card) = screen.state().feature.card().expect("the card");
        assert_eq!(thread.as_str(), "thread-l1");
        assert_eq!(card.lead.as_str(), "lead");
        assert!(card.can_resume);
        assert!(card.detail.is_some_and(|detail| detail.delivery.held));
    }

    screen
        .state_mut()
        .feature
        .enqueue_card(LaneCardAction::ResumeNotifications {
            lane: LaneId::new("l1").unwrap(),
        });
    let sent = docked_asked(&mut screen);
    let Command::Lanes(LanesCommand::ResumeLaneDeliveries(resume)) = command_of(&sent[0]) else {
        panic!("a resume was expected");
    };
    assert_eq!(resume.lead_thread_id.as_str(), "lead");
    assert_eq!(resume.expected_lead_root_run_id.as_str(), "run-lead");
    assert_eq!(resume.expected_management_revision, Revision(3));
    docked_answer(&mut screen, sent[0].tag, ok_command());
    assert_eq!(
        screen.state().feature.card().unwrap().1.status,
        "Resume notifications: accepted"
    );
}

// Given: the selected thread is a lane of `lead`, with the Lanes tab hidden
// When: the core refuses the card's read of the lead's root runs
// Then: the card shows the refusal, the tab's status stays clear, and the card offers no
//       resume without a root run
#[test]
fn a_refused_card_lead_root_read_is_shown_on_the_card_not_the_tab() {
    let mut screen = docked(Some("thread-l1"), Some(("thread-l1", "lead")));
    let first = docked_asked(&mut screen);
    docked_answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![lane_on_thread("l1", "thread-l1", 3)]),
    );
    docked_answer(
        &mut screen,
        tag_of(&first, is_roots),
        FeatureReply::Query(Err(FeatureError::new("busy"))),
    );
    let feature = &screen.state().feature;
    assert_eq!(feature.status, "");
    let (_, card) = feature.card().expect("the card");
    assert_eq!(card.status, "busy");
    assert!(!card.can_resume);
}

// Given: a thread the core names no lead for, with the Lanes tab hidden
// When: the passes run
// Then: nothing is read for it
#[test]
fn a_thread_that_is_no_lane_reads_nothing_while_the_tab_is_hidden() {
    let mut screen = docked(Some("lead"), None);
    assert!(docked_asked(&mut screen).is_empty());
    assert!(screen.state().feature.card().is_none());
}

// Given: a lane thread's menu asking for its lane twice, and the lane on the lead's second
//        page
// When: the pages are answered, a detach is chosen and another client then detaches it
// Then: one read per page is made, the detach names the listed revision, and the event
//       takes the lane's operations off the menu
#[test]
fn a_menu_lookup_is_asked_once_pages_to_the_lane_and_follows_its_events() {
    let mut screen = docked(None, None);
    let thread = ThreadId::new("thread-l9").unwrap();
    let lead = ThreadId::new("lead").unwrap();
    for _ in 0..2 {
        screen
            .state_mut()
            .feature
            .enqueue_sidebar(LaneIntent::Lookup {
                thread: thread.clone(),
                lead: lead.clone(),
            });
    }
    let first = docked_asked(&mut screen);
    assert_eq!(lookups_of(&first), [("lead".to_owned(), None)]);
    assert_eq!(screen.state().feature.menu().entry(&thread), None);
    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Lookup {
            thread: thread.clone(),
            lead: lead.clone(),
        });
    docked_answer(
        &mut screen,
        first[0].tag,
        lanes_then(vec![lane_on_thread("l1", "thread-l1", 3)], "page-2"),
    );
    let second = docked_asked(&mut screen);
    assert_eq!(
        lookups_of(&second),
        [("lead".to_owned(), Some("page-2".to_owned()))]
    );
    docked_answer(
        &mut screen,
        second[0].tag,
        lanes(vec![lane_on_thread("l9", "thread-l9", 7)]),
    );
    assert_eq!(
        screen.state().feature.menu().entry(&thread),
        Some(&LaneMenuEntry::Managed {
            lane: LaneId::new("l9").unwrap(),
            revision: Revision(7),
        })
    );

    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Manage {
            lane: LaneId::new("l9").unwrap(),
            revision: Revision(7),
            action: LaneManagementAction::Detach,
        });
    let sent = docked_asked(&mut screen);
    let manage = manage_of(&sent[0]);
    assert_eq!(manage.request.lane_id.as_str(), "l9");
    assert_eq!(manage.request.expected_management_revision, Revision(7));
    assert!(matches!(
        manage.request.action,
        LaneManagementAction::Detach
    ));

    let mut detached = lane_on_thread("l9", "thread-l9", 8);
    detached["policy"] = json!("detached");
    detached.as_object_mut().unwrap().remove("lead_thread_id");
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Lanes(LanesEvent::LaneChanged {
            lane: serde_json::from_value(detached).unwrap(),
            also_for: vec![],
        }));
    assert_eq!(
        screen.state().feature.menu().entry(&thread),
        Some(&LaneMenuEntry::NotManaged)
    );

    // A lane the lead's last page does not hold is not offered, and not asked for again.
    let gone = ThreadId::new("thread-gone").unwrap();
    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Lookup {
            thread: gone.clone(),
            lead: lead.clone(),
        });
    let asked_gone = docked_asked(&mut screen);
    docked_answer(&mut screen, asked_gone[0].tag, lanes(vec![]));
    assert_eq!(
        screen.state().feature.menu().entry(&gone),
        Some(&LaneMenuEntry::NotManaged)
    );
    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Lookup { thread: gone, lead });
    assert!(docked_asked(&mut screen).is_empty());
}

// Given: a lane thread's menu looking up its lane, and the core refusing the read
// When: the menu asks again, then the user asks to read it again
// Then: the menu says the lane could not be read without asking on its own, and the retry
//       reads it and offers its operations
#[test]
fn a_refused_menu_lookup_is_shown_and_read_again_only_when_asked() {
    let mut screen = docked(None, None);
    let thread = ThreadId::new("thread-l9").unwrap();
    let lead = ThreadId::new("lead").unwrap();
    let lookup = LaneIntent::Lookup {
        thread: thread.clone(),
        lead: lead.clone(),
    };
    screen.state_mut().feature.enqueue_sidebar(lookup.clone());
    let first = docked_asked(&mut screen);
    docked_answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Err(FeatureError::new("busy"))),
    );
    assert_eq!(
        screen.state().feature.menu().entry(&thread),
        Some(&LaneMenuEntry::Unreadable)
    );
    screen.state_mut().feature.enqueue_sidebar(lookup);
    assert!(docked_asked(&mut screen).is_empty());

    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Retry {
            thread: thread.clone(),
            lead,
        });
    let retry = docked_asked(&mut screen);
    assert_eq!(lookups_of(&retry), [("lead".to_owned(), None)]);
    assert_eq!(screen.state().feature.menu().entry(&thread), None);
    docked_answer(
        &mut screen,
        retry[0].tag,
        lanes(vec![lane_on_thread("l9", "thread-l9", 7)]),
    );
    assert_eq!(
        screen.state().feature.menu().entry(&thread),
        Some(&LaneMenuEntry::Managed {
            lane: LaneId::new("l9").unwrap(),
            revision: Revision(7),
        })
    );
}

// Given: the Lanes tab hidden, and a detach chosen from a lane thread's menu
// When: the core refuses it as stale, then reports an unknown outcome for the next one,
//       and then accepts it
// Then: each refusal is shown with the menu, and the acceptance clears it
#[test]
fn a_menu_lane_operation_reports_its_refusal_with_the_menu() {
    let mut screen = docked(None, None);
    let detach = LaneIntent::Manage {
        lane: LaneId::new("l9").unwrap(),
        revision: Revision(7),
        action: LaneManagementAction::Detach,
    };
    screen.state_mut().feature.enqueue_sidebar(detach.clone());
    let sent = docked_asked(&mut screen);
    let mut refusal = FeatureError::new("stale_management_revision");
    refusal.code = Some(ErrorCode::StaleRevision);
    docked_answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(refusal)),
    );
    assert_eq!(
        screen.state().feature.menu().notice(),
        Some("Detach lane: stale_management_revision")
    );

    screen.state_mut().feature.enqueue_sidebar(detach);
    let sent = docked_asked(&mut screen);
    assert_eq!(screen.state().feature.menu().notice(), None);
    docked_answer(
        &mut screen,
        sent[0].tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    assert_eq!(
        screen.state().feature.menu().notice(),
        Some("Detach lane: outcome unknown, not resent — connection lost")
    );
    docked_answer(&mut screen, sent[0].tag, ok_command());
    assert_eq!(screen.state().feature.menu().notice(), None);
}

// Given: the Lanes tab shown for another thread
// When: a lane thread's menu chooses to discard its lane
// Then: the confirmation opens with the thread's title and reads the lane's preview
#[test]
fn a_close_chosen_from_a_menu_opens_the_confirmation_and_reads_the_preview() {
    let mut screen = docked(Some("other"), None);
    screen.state_mut().visible = true;
    docked_asked(&mut screen);
    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Close {
            lane: LaneId::new("l1").unwrap(),
            title: "the lane thread".into(),
            choice: CloseChoice::Discard,
        });
    let read = docked_asked(&mut screen);
    let tag = tag_of(&read, is_preview);
    screen.get_by_role_and_label(Role::Label, "Discard lane");
    screen.get_by_label("the lane thread");
    screen.get_by_label(crate::panes::lane_widgets::LOADING_BLOCKER);
    docked_answer(&mut screen, tag, preview(3, 5, 2));
    assert!(
        screen
            .query_by_label(crate::panes::lane_widgets::LOADING_BLOCKER)
            .is_none()
    );
    screen.get_by_label("Latest Ready (#4)");
}

/// A lane thread's lane as the core lists or announces it, with the close that stands.
fn lane_with_close(id: &str, thread: &str, close: Option<&str>) -> Value {
    let mut lane = lane_on_thread(id, thread, 3);
    if let Some(kind) = close {
        lane["current_close"] = json!({"close_id": "close-1", "kind": kind});
    }
    lane
}

fn lane_changed(lane: Value) -> UiEvent {
    UiEvent::Lanes(LanesEvent::LaneChanged {
        lane: serde_json::from_value(lane).unwrap(),
        also_for: vec![],
    })
}

// Given: a lane thread whose lookup was asked for by its row
// When: the row's ask is queued, sent, answered with a standing close, and then announced
//       with each kind of close and with none
// Then: the menu counts the thread as asked for from the moment it is queued, without a
//       close until the lane is read; afterwards it carries the close the ledger last
//       announced, and no more reads are made
#[test]
fn a_lane_threads_close_is_read_by_its_row_and_follows_the_lane_events() {
    use workbench_protocol::lane_management::LaneCloseRecordKind::{
        Discarded, HumanClosed, LeadClosed,
    };
    let mut screen = docked(None, None);
    let thread = ThreadId::new("thread-l9").unwrap();
    let lead = ThreadId::new("lead").unwrap();
    assert!(!screen.state().feature.menu().is_known(&thread));
    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Lookup {
            thread: thread.clone(),
            lead,
        });
    assert!(
        screen.state().feature.menu().is_known(&thread),
        "queued, not yet sent: the row must not ask again"
    );
    let first = docked_asked(&mut screen);
    assert_eq!(lookups_of(&first), [("lead".to_owned(), None)]);
    let menu = screen.state().feature.menu();
    assert!(menu.is_known(&thread), "sent, not yet answered");
    assert_eq!(menu.entry(&thread), None);
    assert_eq!(menu.current_close(&thread), None);

    docked_answer(
        &mut screen,
        first[0].tag,
        lanes(vec![lane_with_close(
            "l9",
            "thread-l9",
            Some("lead_closed"),
        )]),
    );
    assert_eq!(
        screen.state().feature.menu().current_close(&thread),
        Some(LeadClosed)
    );

    for (close, expected) in [
        (Some("human_closed"), Some(HumanClosed)),
        (Some("discarded"), Some(Discarded)),
        (None, None),
        (Some("lead_closed"), Some(LeadClosed)),
        (None, None),
    ] {
        screen
            .state_mut()
            .feature
            .event(&lane_changed(lane_with_close("l9", "thread-l9", close)));
        let menu = screen.state().feature.menu();
        assert_eq!(menu.current_close(&thread), expected);
        assert!(matches!(
            menu.entry(&thread),
            Some(LaneMenuEntry::Managed { .. })
        ));
    }
    assert!(docked_asked(&mut screen).is_empty());
}

// Given: a lane thread read with a standing close, its lane then detached
// When: the detach is announced, and later the connection is reset
// Then: a detached lane has no close badge, and a reset forgets the read so the row asks
//       for the lane again
#[test]
fn a_detach_and_a_reset_take_the_close_off_the_menu() {
    let mut screen = docked(None, None);
    let thread = ThreadId::new("thread-l9").unwrap();
    screen
        .state_mut()
        .feature
        .event(&lane_changed(lane_with_close(
            "l9",
            "thread-l9",
            Some("human_closed"),
        )));
    assert!(
        screen
            .state()
            .feature
            .menu()
            .current_close(&thread)
            .is_some()
    );

    let mut detached = lane_with_close("l9", "thread-l9", Some("human_closed"));
    detached["policy"] = json!("detached");
    detached.as_object_mut().unwrap().remove("lead_thread_id");
    screen.state_mut().feature.event(&lane_changed(detached));
    let menu = screen.state().feature.menu();
    assert_eq!(menu.current_close(&thread), None);
    assert_eq!(menu.entry(&thread), Some(&LaneMenuEntry::NotManaged));

    screen
        .state_mut()
        .feature
        .event(&lane_changed(lane_with_close(
            "l9",
            "thread-l9",
            Some("discarded"),
        )));
    assert!(
        screen
            .state()
            .feature
            .menu()
            .current_close(&thread)
            .is_some()
    );
    screen.state_mut().feature.reset();
    let menu = screen.state().feature.menu();
    assert_eq!(menu.current_close(&thread), None);
    assert!(!menu.is_known(&thread));
}

// Given: a lane thread whose lookup the core refuses, or whose lane the lead does not list
// When: the menu is read
// Then: both count as read, so a row asks no more, and neither shows a close
#[test]
fn a_refused_or_missing_lane_is_known_without_a_close() {
    let mut screen = docked(None, None);
    let lead = ThreadId::new("lead").unwrap();
    let refused = ThreadId::new("thread-refused").unwrap();
    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Lookup {
            thread: refused.clone(),
            lead: lead.clone(),
        });
    let first = docked_asked(&mut screen);
    docked_answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Err(FeatureError::new("busy"))),
    );
    let gone = ThreadId::new("thread-gone").unwrap();
    screen
        .state_mut()
        .feature
        .enqueue_sidebar(LaneIntent::Lookup {
            thread: gone.clone(),
            lead,
        });
    let second = docked_asked(&mut screen);
    docked_answer(&mut screen, second[0].tag, lanes(vec![]));
    let menu = screen.state().feature.menu();
    for thread in [&refused, &gone] {
        assert!(menu.is_known(thread));
        assert_eq!(menu.current_close(thread), None);
    }
    assert!(docked_asked(&mut screen).is_empty());
}

// Given: ten lanes the lead manages and ten detached ones in a pane that fills its tab
// When: a managed lane is opened and its detail arrives
// Then: the detail starts inside the pane at once, with no scrolling, and each list kept room
#[test]
fn an_opened_lane_is_in_view_in_a_pane_with_both_lists() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.state_mut().in_pane = true;
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_roots),
        roots(vec!["run-lead"]),
    );
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(
            (0..10)
                .map(|n| summary(&format!("m{n}"), "attached", 3))
                .collect(),
        ),
    );
    answer(
        &mut screen,
        tag_of(&first, is_detached_list),
        lanes(
            (0..10)
                .map(|n| summary(&format!("d{n}"), "detached", 3))
                .collect(),
        ),
    );
    screen.run();
    unfold(&mut screen, "Detached lanes · 10");
    screen
        .get_by_role_and_label(Role::Button, "objective m0")
        .click();
    let detail_ask = asked(&mut screen);
    answer(&mut screen, detail_ask[0].tag, detail("m0", false, 3));
    screen.run();
    crate::core_client::features::execution::tests::capture(&mut screen, "lanes-detail");
    let heading = screen
        .get_by_role_and_label(Role::Label, "objective m0")
        .rect();
    assert!(
        heading.top() >= 0.0 && heading.bottom() <= 600.0,
        "the detail is in the pane: {heading:?}"
    );
    let detached = screen
        .get_all_by_label_contains("Detached: objective d0")
        .next()
        .unwrap();
    assert!(
        detached.rect().height() > 0.0,
        "the detached list is still drawn"
    );
}

// Given: a pane too short to show a lane's detail beside the two lists, the detail opened
// When: another thread is selected, then the lead again, and the same lane is opened again
// Then: the detail's top is scrolled into view again, by that opening and not by the lane's id
#[test]
fn opening_the_same_lane_again_after_a_thread_switch_scrolls_to_its_detail() {
    const HEIGHT: f32 = 120.0;
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(800.0, HEIGHT));
    let populate = |screen: &mut egui_kittest::Harness<
        'static,
        crate::core_client::features::execution::tests::Screen,
    >,
                    first: &[FeatureAction]| {
        answer(screen, tag_of(first, is_roots), roots(vec!["run-lead"]));
        answer(
            screen,
            tag_of(first, is_list),
            lanes(
                (0..10)
                    .map(|n| summary(&format!("m{n}"), "attached", 3))
                    .collect(),
            ),
        );
        answer(
            screen,
            tag_of(first, is_detached_list),
            lanes(
                (0..10)
                    .map(|n| summary(&format!("d{n}"), "detached", 3))
                    .collect(),
            ),
        );
        screen.run();
    };
    let open = |screen: &mut egui_kittest::Harness<
        'static,
        crate::core_client::features::execution::tests::Screen,
    >| {
        screen
            .get_by_role_and_label(Role::Button, "objective m0")
            .click();
        let detail_ask = asked(screen);
        answer(screen, detail_ask[0].tag, detail("m0", false, 3));
        screen.run_steps(4);
        let heading = screen
            .get_by_role_and_label(Role::Label, "objective m0")
            .rect();
        assert!(
            heading.top() >= 0.0 && heading.center().y <= HEIGHT,
            "the detail's top is in view: {heading:?}"
        );
    };
    let first = asked(&mut screen);
    populate(&mut screen, &first);
    open(&mut screen);

    screen.state_mut().selection.thread = Some(ThreadId::new("other").unwrap());
    asked(&mut screen);
    screen.state_mut().selection.thread = Some(ThreadId::new("lead").unwrap());
    let back = asked(&mut screen);
    populate(&mut screen, &back);
    open(&mut screen);
}

// Given: the first read of the managed lanes and of the detached ones failed
// When: the tab is drawn / Then: each has a button that reads it again from the first page, and
//       the empty list is not claimed to be empty
#[test]
fn a_failed_first_read_has_a_retry_and_is_not_told_as_an_empty_list() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_roots),
        roots(vec!["run-lead"]),
    );
    let failure = || FeatureReply::Query(Err(FeatureError::new("the core went away")));
    answer(&mut screen, tag_of(&first, is_list), failure());
    answer(&mut screen, tag_of(&first, is_detached_list), failure());
    assert!(
        screen
            .query_by_label("This thread manages no lanes.")
            .is_none()
    );
    screen.get_by_label("Retry loading detached lanes");
    screen.get_by_label("Retry loading lanes").click();
    let again = asked(&mut screen);
    assert!(
        again
            .iter()
            .any(|a| matches!(&a.request, FeatureRequest::Query(q) if is_list(q)))
    );
    assert!(
        screen.query_by_label("Retry loading lanes").is_none(),
        "the button waits for the new read"
    );
}

fn link_reads(actions: &[FeatureAction]) -> Vec<(u64, String)> {
    actions
        .iter()
        .filter_map(|a| match &a.request {
            FeatureRequest::Query(Query::Lanes(LanesQuery::GetLane { lane_id })) => {
                Some((a.tag, lane_id.as_str().to_owned()))
            }
            _ => None,
        })
        .collect()
}

// Given: the cut on screen is being replaced, and a conversation link names a lane the client
//        does not know
// When: passes run during the replacement, the install resets the feature, and passes run again
// Then: nothing is asked during the replacement; the ledger is asked once afterwards, and its
//       answer opens the lane's thread (the ask is neither lost at the reset nor made twice)
#[test]
fn a_lane_link_pressed_during_the_replacement_is_asked_once_after_the_install() {
    let mut screen = docked(None, None);
    docked_asked(&mut screen);
    screen.state_mut().reads_held = true;
    screen
        .state_mut()
        .feature
        .ask_lane_link(LaneId::new("l1").unwrap(), 4);
    assert!(
        link_reads(&docked_asked(&mut screen)).is_empty(),
        "nothing is asked while the cut is replaced"
    );

    screen.state_mut().feature.reset();
    screen.state_mut().reads_held = false;
    let asked = link_reads(&docked_asked(&mut screen));
    assert_eq!(asked.len(), 1, "asked once after the install: {asked:?}");
    assert_eq!(asked[0].1, "l1");
    assert!(
        link_reads(&docked_asked(&mut screen)).is_empty(),
        "and not again at the next pass"
    );

    docked_answer(&mut screen, asked[0].0, detail("l1", false, 3));
    assert_eq!(
        screen
            .state_mut()
            .feature
            .take_lane_link_outcome()
            .map(|(epoch, thread)| (epoch, thread.map(|t| t.to_string()))),
        Some((4, Some("thread-l1".to_owned())))
    );
}

// Given: a conversation link was asked of the ledger and not yet answered
// When: the install resets the feature, and the answer arrives
// Then: the answer is still the link's outcome
#[test]
fn a_lane_link_in_flight_at_the_install_still_gets_its_answer() {
    let mut screen = docked(None, None);
    docked_asked(&mut screen);
    screen
        .state_mut()
        .feature
        .ask_lane_link(LaneId::new("l1").unwrap(), 2);
    let asked = link_reads(&docked_asked(&mut screen));
    assert_eq!(asked.len(), 1);

    screen.state_mut().feature.reset();
    assert!(
        link_reads(&docked_asked(&mut screen)).is_empty(),
        "an ask on its way is not made again"
    );
    docked_answer(&mut screen, asked[0].0, detail("l1", false, 3));
    assert_eq!(
        screen
            .state_mut()
            .feature
            .take_lane_link_outcome()
            .map(|(epoch, thread)| (epoch, thread.map(|t| t.to_string()))),
        Some((2, Some("thread-l1".to_owned())))
    );
}

// Given: a conversation link not yet sent, and a connection that is lost
// When: the feature is disconnected and the next session is installed
// Then: the link is finished as unavailable and is not asked after the reconnect
#[test]
fn a_lane_link_not_sent_when_the_connection_is_lost_is_finished_and_not_asked_after_it() {
    let mut screen = docked(None, None);
    docked_asked(&mut screen);
    screen.state_mut().reads_held = true;
    screen
        .state_mut()
        .feature
        .ask_lane_link(LaneId::new("l1").unwrap(), 3);
    docked_asked(&mut screen);

    screen.state_mut().feature.disconnected();
    assert_eq!(
        screen.state_mut().feature.take_lane_link_outcome(),
        Some((3, None))
    );
    screen.state_mut().feature.reset();
    screen.state_mut().reads_held = false;
    assert!(link_reads(&docked_asked(&mut screen)).is_empty());
}

fn unreadable(id: &str, policy: &str, revision: u64) -> Value {
    let mut lane = summary(id, policy, revision);
    lane["latest_report_unreadable"] = json!(true);
    lane
}

// Given: a lead with a lane whose latest report the core cannot read, and a healthy lane (#1899)
// When: the list is drawn and the broken lane is opened
// Then: both lanes stay listed, only the broken row and its card carry the `report unreadable`
//       badge, and the card does not say "no report yet"
#[test]
fn a_lane_whose_report_cannot_be_read_is_badged_and_the_other_lanes_stay_listed() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![
            summary("l1", "attached", 3),
            unreadable("l2", "attached", 3),
        ]),
    );
    screen.get_by_role_and_label(Role::Button, "objective l1");
    screen.get_by_role_and_label(Role::Button, "objective l2");
    let badge = crate::panes::lane_widgets::REPORT_UNREADABLE;
    assert_eq!(screen.query_all_by_label(badge).count(), 1);

    screen
        .get_by_role_and_label(Role::Button, "objective l2")
        .click();
    let detail_ask = asked(&mut screen);
    let broken_detail = query_reply(
        json!({"type": "lanes", "payload": {"type": "lane", "payload": {
        "summary": unreadable("l2", "attached", 3),
        "delivery": {"held": false, "pending_count": 0},
        "attention": []}}}),
    );
    answer(
        &mut screen,
        tag_of(&detail_ask, |q| {
            matches!(q, Query::Lanes(LanesQuery::GetLane { .. }))
        }),
        broken_detail,
    );
    screen.run();
    assert!(screen.query_all_by_label(badge).count() >= 2);
    assert!(screen.query_by_label("no report yet").is_none());
}

// Given: detached lanes of a lead, one of them with a latest report the core cannot read
// When: the detached list is drawn
// Then: all of them are listed and only the broken one carries the `report unreadable` badge
#[test]
fn a_detached_lane_whose_report_cannot_be_read_is_badged_and_the_others_are_not() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    answer(
        &mut screen,
        tag_of(&first, is_detached_list),
        lanes(vec![
            unreadable("l3", "detached", 4),
            summary("l4", "detached", 4),
            summary("l5", "detached", 4),
        ]),
    );
    unfold(&mut screen, "Detached lanes · 3");
    screen.get_by_label("Detached: objective l3");
    screen.get_by_label("Detached: objective l4");
    screen.get_by_label("Detached: objective l5");
    assert_eq!(
        screen
            .query_all_by_label(crate::panes::lane_widgets::REPORT_UNREADABLE)
            .count(),
        1
    );
}

mod board;
mod board_view;
mod drag;
mod pages;
mod record_issues;

/// A page of lanes that also names the lanes the core could not read (#2002).
fn lanes_with_warning(items: Vec<Value>, lane_ids: &[&str], omitted: u32) -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lanes", "payload": {
        "items": items, "snapshot_revision": "1",
        "unreadable_lanes": {"lane_ids": lane_ids, "omitted": omitted}}}}),
    )
}

#[test]
fn a_list_that_left_lanes_out_names_them_beside_the_lanes_it_shows_and_a_clean_reply_removes_it() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes_with_warning(vec![summary("l1", "attached", 3)], &["lane-9"], 2),
    );
    answer(&mut screen, tag_of(&first, is_detached_list), lanes(vec![]));
    screen.get_by_label("objective l1");
    screen.get_by_label("Some lanes could not be read and are not listed: lane-9 (and 2 more).");

    screen.state_mut().feature.event(&lane_changed(
        json!({"lane_id": "l1", "thread_id": "thread-l1", "lead_thread_id": "lead",
            "policy": "attached", "management_revision": "9", "brief_revision": "2",
            "objective_preview": "objective l1", "generation": "1",
            "start": "started", "last_activity_at": "1", "revision": "1"}),
    ));
    let again = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&again, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    answer(&mut screen, tag_of(&again, is_detached_list), lanes(vec![]));
    assert!(
        screen
            .query_by_label_contains("could not be read and are not listed")
            .is_none()
    );
}

#[test]
fn a_list_of_only_unreadable_lanes_shows_the_warning_and_not_that_the_thread_has_no_lanes() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes_with_warning(vec![], &["lane-1", "lane-2"], 0),
    );
    answer(&mut screen, tag_of(&first, is_detached_list), lanes(vec![]));
    screen.get_by_label("Some lanes could not be read and are not listed: lane-1, lane-2.");
    assert!(
        screen
            .query_by_label("This thread manages no lanes.")
            .is_none()
    );
}

#[test]
fn the_detached_list_has_its_own_warning_line() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(&mut screen, tag_of(&first, is_list), lanes(vec![]));
    answer(
        &mut screen,
        tag_of(&first, is_detached_list),
        lanes_with_warning(vec![summary("l1", "detached", 4)], &["lane-7"], 0),
    );
    unfold(&mut screen, "Detached lanes · 1 shown");
    screen.get_by_label("Detached: objective l1");
    screen.get_by_label("Some detached lanes could not be read and are not listed: lane-7.");
    screen.get_by_label("This thread manages no lanes.");
}

// Given: a lane with a pending question and a stall
// When: its detail is drawn in the Lanes tab
// Then: both lines and the routing line are there, which the conversation's card leaves out
#[test]
fn the_lanes_tab_keeps_the_question_and_stall_lines() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    let first = asked(&mut screen);
    answer(
        &mut screen,
        tag_of(&first, is_list),
        lanes(vec![summary("l1", "attached", 3)]),
    );
    screen
        .get_by_role_and_label(Role::Button, "objective l1")
        .click();
    let detail_ask = asked(&mut screen);
    let waiting = query_reply(
        json!({"type": "lanes", "payload": {"type": "lane", "payload": {
        "summary": summary("l1", "attached", 3),
        "delivery": {"held": false, "pending_count": 0},
        "attention": [
            {"tag": "question_pending", "summary": "Which target?", "revision": "1",
                "since": "1", "available_actions": ["inspect"]},
            {"tag": "stall", "summary": "stall", "revision": "1", "since": "1",
                "available_actions": ["inspect"]}]}}}),
    );
    answer(&mut screen, detail_ask[0].tag, waiting);
    screen.run();
    screen.get_by_label("Questions → lead first");
    screen.get_by_label("Question: Which target?");
    screen.get_by_label("Stalled: stall");
}

// Given: each of the five ways a person's management operation is waited for
// When: it is answered by a result that withdrew instructions, and by one that withdrew none
// Then: the place that asked says how many, and says nothing of it otherwise
#[test]
fn a_management_result_says_how_many_instructions_were_withdrawn() {
    let managed = |count: Option<u32>| {
        FeatureReply::Command(Ok(serde_json::from_value(json!({
            "disposition": "accepted",
            "result": {"type": "lanes", "payload": {"type": "managed", "payload": {
                "operation_id": "op", "lane_id": "l1", "thread_id": "thread-l1",
                "lead_thread_id": "lead", "policy": "attached", "management_revision": "2",
                "family_topology_revision": "1", "changed": true, "replayed": false,
                "projection_pending": false, "withdrawn_instructions": count}}}
        }))
        .expect("a management reply")))
    };
    for (count, note) in [
        (Some(2), " — 2 undelivered instructions withdrawn"),
        (None, ""),
    ] {
        let mut feature = LanesFeature::default();
        let mut answered = |pending: Pending| {
            feature.status.clear();
            let tag = feature.tag(pending);
            feature.answer(tag, managed(count));
            feature.status.clone()
        };
        assert_eq!(
            answered(Pending::Command("Lane policy")),
            format!("Lane policy: accepted{note}")
        );
        assert_eq!(
            answered(Pending::Reattach {
                lane: "lane".into(),
                new: "lead".into(),
            }),
            format!("Reattach lane: accepted{note}")
        );
        let moved = answered(Pending::MoveCommand {
            generation: 1,
            label: "Move lane",
        });
        assert_eq!(
            moved,
            count.map_or_else(String::new, |_| format!("Move lane: accepted{note}"))
        );

        let tag = feature.tag(Pending::SidebarCommand("Detach lane"));
        feature.answer(tag, managed(count));
        assert_eq!(
            feature.sidebar_notice,
            count.map(|_| format!("Detach lane: accepted{note}"))
        );

        let thread = ThreadId::new("thread-l1").unwrap();
        feature.card = Some(Card::new(thread.clone(), ThreadId::new("lead").unwrap()));
        let tag = feature.tag(Pending::CardCommand {
            thread,
            label: "Detach lane",
        });
        feature.answer(tag, managed(count));
        assert_eq!(
            feature.card.as_ref().map(|card| card.status.as_str()),
            Some(format!("Detach lane: accepted{note}").as_str())
        );
    }
}
