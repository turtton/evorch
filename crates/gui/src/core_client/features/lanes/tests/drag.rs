//! A lane dragged to another lead: what the drag reads of the lane, what is sent, and how a
//! refusal is told. The sidebar's intents are queued as the sidebar queues them.
use super::*;
use crate::core_client::features::execution::tests::Screen;
use egui_kittest::Harness;

fn lanes_of<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut LanesFeature {
    screen
        .state_mut()
        .feature
        .as_lanes_mut()
        .expect("the lanes feature")
}

fn started(thread: &str, observed: LaneObserved) -> LaneIntent {
    LaneIntent::DragStarted {
        thread: ThreadId::new(thread).unwrap(),
        observed,
    }
}

fn dropped(thread: &str, observed: LaneObserved) -> LaneIntent {
    LaneIntent::Drop {
        thread: ThreadId::new(thread).unwrap(),
        observed,
        target: ThreadId::new("lead-2").unwrap(),
        target_root: RunId::new("run-2").unwrap(),
    }
}

fn lead(thread: &str) -> LaneObserved {
    LaneObserved::Lead(ThreadId::new(thread).unwrap())
}

/// The state the core answers a managed lane's drag with.
fn managed_state(execution: &str, revision: u64) -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lane_management", "payload": {
        "lane_id": "l1", "thread_id": "thread-l1", "lead_thread_id": "lead",
        "policy": "attached", "management_revision": revision.to_string(),
        "lead_execution": execution}}}),
    )
}

fn detached_state() -> FeatureReply {
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lane_management", "payload": {
        "lane_id": "l1", "thread_id": "thread-l1", "lead_thread_id": null,
        "policy": "detached", "management_revision": "4",
        "detached_since_management_revision": "4",
        "family_revision": {"key": "thread-l1", "membership_epoch": "4",
            "archive_revision": "0", "pin_revision": "0"}}}}),
    )
}

fn is_thread_state(query: &Query) -> bool {
    matches!(
        query,
        Query::Lanes(LanesQuery::GetThreadLaneManagement { .. })
    )
}

/// The text a client has of a core's refusal: its code, framed as the connection frames it.
fn framed(code: &str) -> String {
    format!("core refused the request: Conflict: {code}")
}

fn refused(code: &str) -> FeatureReply {
    let mut error = FeatureError::new(framed(code));
    error.code = Some(ErrorCode::Conflict);
    FeatureReply::Command(Err(error))
}

fn commands(actions: &[FeatureAction]) -> Vec<&ManageLane> {
    actions
        .iter()
        .filter(|a| matches!(a.request, FeatureRequest::Command(_)))
        .map(manage_of)
        .collect()
}

/// A screen of the lanes tab whose drag of `observed` was read and answered with `state`.
fn dragged(
    thread: Option<&str>,
    observed: LaneObserved,
    state: FeatureReply,
) -> Harness<'static, Screen> {
    let mut screen = screen(Box::<LanesFeature>::default(), thread);
    // The first list read is answered: a later refresh of the list waits for it.
    let first = asked(&mut screen);
    if thread.is_some() {
        answer(&mut screen, tag_of(&first, is_list), lanes(vec![]));
    }
    lanes_of(&mut screen).enqueue_sidebar(started("thread-l1", observed));
    let sent = asked(&mut screen);
    answer(&mut screen, tag_of(&sent, is_thread_state), state);
    screen
}

// Given: a detached lane being dragged
// When: it is dropped on a root Orchestrator
// Then: the reattach names the management and family revisions the drag read and the root run
//       the drop named; nothing is sent before the drop
#[test]
fn a_detached_lane_is_reattached_with_the_family_the_drag_read() {
    let mut screen = dragged(None, LaneObserved::Detached, detached_state());
    assert!(commands(&asked(&mut screen)).is_empty());
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", LaneObserved::Detached));
    let sent = asked(&mut screen);
    let [manage] = commands(&sent)[..] else {
        panic!("one command was expected");
    };
    assert_eq!(manage.request.expected_management_revision, Revision(4));
    assert!(manage.expected_family_revision.is_some());
    assert!(matches!(
        &manage.request.action,
        LaneManagementAction::Reattach { lead_thread_id, expected_lead_root_run_id }
            if lead_thread_id.as_str() == "lead-2" && expected_lead_root_run_id.as_str() == "run-2"
    ));
}

// Given: a managed lane whose lead stopped
// When: it is dropped on another lead, before and after the state came back
// Then: it is moved at once without a confirmation, whichever came first
#[test]
fn a_lane_of_a_stopped_lead_is_moved_at_once_without_confirmation() {
    for drop_first in [false, true] {
        let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
        asked(&mut screen);
        lanes_of(&mut screen).enqueue_sidebar(started("thread-l1", lead("lead")));
        let sent = asked(&mut screen);
        let tag = tag_of(&sent, is_thread_state);
        if drop_first {
            lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
            assert!(
                commands(&asked(&mut screen)).is_empty(),
                "waits for the state"
            );
            answer(&mut screen, tag, managed_state("stopped", 3));
        } else {
            answer(&mut screen, tag, managed_state("stopped", 3));
            lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
        }
        let sent = asked(&mut screen);
        let [manage] = commands(&sent)[..] else {
            panic!("one command was expected");
        };
        assert_eq!(manage.request.expected_management_revision, Revision(3));
        assert_eq!(manage.expected_family_revision, None);
        assert!(matches!(
            &manage.request.action,
            LaneManagementAction::Move {
                confirmed_live_lead: None,
                ..
            }
        ));
    }
}

// Given: a managed lane whose lead is running
// When: it is dropped on another lead
// Then: nothing is sent until the dialog's "Move lane"; Cancel sends nothing; the confirmation
//       names the old lead
#[test]
fn a_lane_of_a_running_lead_waits_for_the_confirmation() {
    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("live", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    assert!(commands(&asked(&mut screen)).is_empty());
    screen.get_by_label("Move lane?");
    screen.get_by_label("Cancel").click();
    screen.run();
    assert!(commands(&asked(&mut screen)).is_empty());
    assert!(lanes_of(&mut screen).moving.is_none());

    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("live", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    asked(&mut screen);
    screen.get_by_label("Move lane").click();
    let sent = asked(&mut screen);
    let [manage] = commands(&sent)[..] else {
        panic!("one command was expected");
    };
    assert!(matches!(
        &manage.request.action,
        LaneManagementAction::Move { confirmed_live_lead: Some(old), .. } if old.as_str() == "lead"
    ));
}

// Given: a lane that was dropped as the lead of a stopped one and refused as needing a
//        confirmation because the lead started
// Then: the dialog opens, saying so, and confirming sends the move with the lead
#[test]
fn a_lead_that_started_after_the_drop_asks_for_the_confirmation() {
    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("stopped", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    let sent = asked(&mut screen);
    answer(
        &mut screen,
        sent.iter()
            .find(|a| matches!(a.request, FeatureRequest::Command(_)))
            .unwrap()
            .tag,
        refused("lead_live_confirmation_required"),
    );
    screen.get_by_label("Move lane?");
    screen.get_by_label("The lead started after you dropped the lane.");
    assert_eq!(lanes_of(&mut screen).move_notice, None);
    screen.get_by_label("Move lane").click();
    let sent = asked(&mut screen);
    assert!(matches!(
        &commands(&sent)[0].request.action,
        LaneManagementAction::Move {
            confirmed_live_lead: Some(_),
            ..
        }
    ));
}

// Given: a drag that read what the sidebar did not show, or a lane that changed
// When: it is dropped
// Then: nothing is sent and the person is told to drag again; a lane led remotely is not moved
#[test]
fn a_drag_that_no_longer_matches_the_lane_sends_nothing() {
    // The sidebar showed a lead; the core says the lane is detached.
    let mut screen = dragged(None, lead("lead"), detached_state());
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    assert!(commands(&asked(&mut screen)).is_empty());
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some(super::super::move_lane::CHANGED)
    );

    // The sidebar showed a detached lane; the core says another lead has it.
    let mut screen = dragged(None, LaneObserved::Detached, managed_state("stopped", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", LaneObserved::Detached));
    assert!(commands(&asked(&mut screen)).is_empty());
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some(super::super::move_lane::CHANGED)
    );

    // The lane changed after the state was read.
    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("stopped", 3));
    let mut moved = lane_on_thread("l1", "thread-l1", 4);
    moved["lead_thread_id"] = json!("lead");
    screen.state_mut().feature.event(&lane_changed(moved));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    assert!(commands(&asked(&mut screen)).is_empty());
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some(super::super::move_lane::CHANGED)
    );

    // A remote lead's lane is not moved here.
    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("remote", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    assert!(commands(&asked(&mut screen)).is_empty());
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some(super::super::move_lane::REMOTE)
    );
}

// Given: a lane that changed while its state was being read
// When: the answer comes
// Then: it is read again, and only that second answer is acted on
#[test]
fn a_lane_event_during_the_read_makes_the_drag_read_again() {
    let mut screen = screen(Box::<LanesFeature>::default(), Some("lead"));
    asked(&mut screen);
    lanes_of(&mut screen).enqueue_sidebar(started("thread-l1", lead("lead")));
    let sent = asked(&mut screen);
    let first = tag_of(&sent, is_thread_state);
    screen.state_mut().feature.query_sending(first);
    screen
        .state_mut()
        .feature
        .event(&lane_changed(lane_on_thread("l1", "thread-l1", 4)));
    answer(&mut screen, first, managed_state("stopped", 3));
    let again = asked(&mut screen);
    let second = tag_of(&again, is_thread_state);
    assert_ne!(first, second);
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    answer(&mut screen, second, managed_state("stopped", 4));
    let sent = asked(&mut screen);
    assert_eq!(
        commands(&sent)[0].request.expected_management_revision,
        Revision(4)
    );
}

// Given: a move the core refused for each reason with words of its own
// Then: the person reads the shared words (never the code), and the lane stays where it was
#[test]
fn a_refused_move_is_told_in_words_and_not_as_a_code() {
    let cases = [
        ("stale_management_revision", super::super::move_lane::CHANGED.to_owned()),
        ("federated_lead", super::super::move_lane::REMOTE.to_owned()),
        ("human_action_required", "Only a person can move a lane.".to_owned()),
        (
            "question_exceeds_page_bytes",
            "\u{201c}thread-l1\u{201d} has a pending question too large to hand over to \u{201c}lead-2\u{201d}. Answer or route the lane's pending questions first, then move it.".to_owned(),
        ),
        (
            "storage_unavailable",
            "Could not move the lane right now; nothing changed. Try again.".to_owned(),
        ),
    ];
    for (code, words) in cases {
        let mut screen = dragged(Some("lead"), lead("lead"), managed_state("stopped", 3));
        lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
        let sent = asked(&mut screen);
        answer(&mut screen, sent.last().unwrap().tag, refused(code));
        assert_eq!(lanes_of(&mut screen).move_notice, Some(words), "{code}");
    }
}

// Given: a lane with a record that cannot be read, in the drag's read and in the move
// Then: both tell the same words, the first sends no command, and the notice survives a failed
//       list read, a thread that is not selected, and goes only with its dismissal
#[test]
fn an_unreadable_lane_is_told_the_same_whichever_step_found_it_and_stays_until_dismissed() {
    let unreadable = "\u{201c}thread-l1\u{201d} was not moved: some of its saved records (its latest report, questions or undelivered notices) cannot be read by this version, so nothing was changed. Other lanes are not affected. Report the lane and this error to the core operator. On Desktop, you can use \u{201c}Report a problem\u{2026}\u{201d} if available.";

    let mut screen = dragged(
        Some("lead"),
        lead("lead"),
        FeatureReply::Query(Err(FeatureError::new(framed("lane_records_unreadable")))),
    );
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    assert!(commands(&asked(&mut screen)).is_empty());
    // The drag's read named no lane yet: the words still name the lane the drop carried.
    assert!(
        lanes_of(&mut screen)
            .move_notice
            .as_deref()
            .is_some_and(|text| text.contains("cannot be read by this version"))
    );

    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("stopped", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    let sent = asked(&mut screen);
    answer(
        &mut screen,
        sent.last().unwrap().tag,
        refused("lane_records_unreadable"),
    );
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some(unreadable)
    );
    screen.get_by_label_contains("cannot be read by this version");

    // The lead's list fails to read, then another thread is selected, then none: the notice stays.
    let first = asked(&mut screen);
    let list = tag_of(&first, is_list);
    answer(
        &mut screen,
        list,
        FeatureReply::Query(Err(FeatureError::new("storage_unavailable"))),
    );
    assert!(!lanes_of(&mut screen).status.is_empty());
    screen.state_mut().selection.thread = Some(ThreadId::new("other").unwrap());
    screen.run();
    screen.state_mut().selection.thread = None;
    screen.run();
    screen.get_by_label_contains("cannot be read by this version");
    screen.get_by_label("Dismiss lane move notice").click();
    screen.run();
    assert!(
        screen
            .query_by_label_contains("cannot be read by this version")
            .is_none()
    );
}

// Given: a move whose answer was lost
// Then: the existing words for an unknown outcome are shown, the tag is kept for the answer that
//       resolves it, and nothing is sent again
#[test]
fn a_move_whose_outcome_is_unknown_says_so_and_is_not_sent_again() {
    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("stopped", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    let sent = asked(&mut screen);
    let tag = sent.last().unwrap().tag;
    answer(
        &mut screen,
        tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some("Move lane: outcome unknown, not resent — connection lost")
    );
    assert!(lanes_of(&mut screen).pending.contains_key(&tag));
    assert!(commands(&asked(&mut screen)).is_empty());
}

// Given: a move whose outcome was unknown and whose notice is on screen
// When: the same tag answers with success
// Then: the notice of the unknown outcome is gone
#[test]
fn a_move_that_turns_out_applied_takes_the_unknown_outcome_notice_away() {
    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("stopped", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    let sent = asked(&mut screen);
    let tag = sent.last().unwrap().tag;
    answer(
        &mut screen,
        tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    assert!(lanes_of(&mut screen).move_notice.is_some());
    answer(&mut screen, tag, ok_command());
    assert_eq!(lanes_of(&mut screen).move_notice, None);
}

// Given: a move whose outcome was unknown, and a notice since put in its place
// When: the same tag answers with success
// Then: the newer notice stays
#[test]
fn a_late_success_leaves_a_newer_notice_alone() {
    let mut screen = dragged(Some("lead"), lead("lead"), managed_state("stopped", 3));
    lanes_of(&mut screen).enqueue_sidebar(dropped("thread-l1", lead("lead")));
    let sent = asked(&mut screen);
    let tag = sent.last().unwrap().tag;
    answer(
        &mut screen,
        tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    lanes_of(&mut screen).move_notice = Some("a newer notice".to_owned());
    answer(&mut screen, tag, ok_command());
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some("a newer notice")
    );
}

// Given: the Reattach button of a detached lane
// When: the core refuses, in the state read and in the command
// Then: the words are the shared ones in `move_notice`, which a failed read of the lists does not
//       replace; Detach and policy failures keep their old form in the status
#[test]
fn the_reattach_button_tells_a_refusal_in_the_shared_words() {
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
    answer(
        &mut screen,
        tag_of(&first, is_detached_list),
        lanes(vec![summary("d1", "detached", 4)]),
    );
    unfold(&mut screen, "Detached lanes · 1");
    screen.get_by_label("Reattach").click();
    let asks = asked(&mut screen);
    let state = tag_of(&asks, |q| {
        matches!(q, Query::Lanes(LanesQuery::GetLaneManagement { .. }))
    });
    answer(
        &mut screen,
        state,
        FeatureReply::Query(Err(FeatureError::new(framed("lane_records_unreadable")))),
    );
    assert!(
        lanes_of(&mut screen)
            .move_notice
            .as_deref()
            .is_some_and(|text| text.contains("cannot be read by this version"))
    );
    // The lead's root run the first press asked for is answered, so that the next press waits
    // for nothing else.
    answer(
        &mut screen,
        tag_of(&asks, is_roots),
        roots(vec!["run-lead"]),
    );

    screen.get_by_label("Reattach").click();
    let asks = asked(&mut screen);
    let state = tag_of(&asks, |q| {
        matches!(q, Query::Lanes(LanesQuery::GetLaneManagement { .. }))
    });
    answer(&mut screen, state, detached_state());
    answer(
        &mut screen,
        tag_of(&asks, is_roots),
        roots(vec!["run-lead"]),
    );
    let sent = asked(&mut screen);
    let command = sent
        .iter()
        .find(|a| matches!(a.request, FeatureRequest::Command(_)))
        .unwrap();
    answer(&mut screen, command.tag, refused("lane_pinned"));
    assert_eq!(
        lanes_of(&mut screen).move_notice.as_deref(),
        Some("Unpin the detached lane before attaching it.")
    );
    assert!(lanes_of(&mut screen).status.is_empty());

    screen.get_by_label("Detach lane").click();
    let sent = asked(&mut screen);
    let detach = sent
        .iter()
        .find(|a| matches!(a.request, FeatureRequest::Command(_)))
        .expect("the detach was sent");
    answer(
        &mut screen,
        detach.tag,
        refused("stale_management_revision"),
    );
    assert_eq!(
        lanes_of(&mut screen).status,
        format!("Detach lane: {}", framed("stale_management_revision"))
    );
}
