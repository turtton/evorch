//! The fold of lane notices to check on the board: its pages, its failures, when it is read
//! again and what each line says.
use super::*;
use egui_kittest::Harness;

/// A read of the records the screen asked for and that is not answered yet.
#[derive(Debug)]
struct RecordRead {
    tag: u64,
    thread: String,
    cursor: Option<String>,
}

fn shown(thread: &str, lane_of: Option<(&str, &str)>) -> Harness<'static, Docked> {
    let mut screen = docked(Some(thread), lane_of);
    screen.set_size(egui::vec2(900.0, 4000.0));
    screen.state_mut().visible = true;
    screen
}

/// Draws and answers every other read until nothing more is asked; returns the reads of the
/// records, left unanswered.
fn record_reads(screen: &mut Harness<'_, Docked>) -> Vec<RecordRead> {
    let mut reads = Vec::new();
    loop {
        let actions = docked_asked(screen);
        if actions.is_empty() {
            return reads;
        }
        for action in actions {
            let reply = match &action.request {
                FeatureRequest::Query(Query::Lanes(LanesQuery::ListLaneRecordIssues(list))) => {
                    assert_eq!(list.page.limit, 32);
                    reads.push(RecordRead {
                        tag: action.tag,
                        thread: list.thread.as_str().to_owned(),
                        cursor: list.page.cursor.as_ref().map(|c| c.as_str().to_owned()),
                    });
                    None
                }
                FeatureRequest::Query(Query::Lanes(LanesQuery::ListLanes(_))) => {
                    Some(lanes(Vec::new()))
                }
                FeatureRequest::Query(Query::Execution(ExecutionQuery::ListRunDetails(_))) => {
                    Some(roots(vec!["run-lead"]))
                }
                _ => board_reply(&action),
            };
            if let Some(reply) = reply {
                screen.state_mut().feature.reply(action.tag, reply);
            }
        }
    }
}

/// The only read of the records asked for since the last call.
fn record_read(screen: &mut Harness<'_, Docked>) -> RecordRead {
    let mut reads = record_reads(screen);
    assert_eq!(reads.len(), 1, "{reads:?}");
    reads.remove(0)
}

fn page(items: Vec<Value>, next: Option<&str>, revision: &str) -> FeatureReply {
    let mut page = json!({"items": items, "snapshot_revision": revision});
    if let Some(next) = next {
        page["next_cursor"] = json!(next);
    }
    query_reply(
        json!({"type": "lanes", "payload": {"type": "lane_record_issues",
        "payload": page}}),
    )
}

fn notice(lane: &str, reason: &str, state: &str, receipt: &str) -> Value {
    json!({"lane_id": lane, "issue": {"type": "notice", "payload": {
        "kind": "ready", "reason": reason, "state": state, "receipt": receipt}}})
}

fn unreadable(lane: &str) -> Value {
    notice(lane, "unreadable", "pending", "not_received")
}

fn line(lane: &str) -> String {
    format!("{lane}: ready — cannot be read by this version; waiting; no receipt marker")
}

/// A record of which nothing can be shown.
fn anonymous() -> Value {
    json!({"issue": {"type": "notice", "payload": {
        "reason": "unreadable", "state": "unknown", "receipt": "not_received"}}})
}

fn press(screen: &mut Harness<'_, Docked>, label: &str) {
    screen.get_by_label(label).click();
    screen.run_steps(2);
}

fn fold_drawn(screen: &Harness<'_, Docked>) -> bool {
    screen
        .query_by_label_contains("Lane notices to check")
        .is_some()
}

// Given: 33 records, the first page of which holds 32
// When: the fold is opened and one further page asked for
// Then: the heading says 32 are shown with more to show, then 33 with nothing further
#[test]
fn the_records_past_the_first_page_are_read_with_its_cursor() {
    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    assert_eq!(
        (first.thread.as_str(), first.cursor.as_deref()),
        ("lead", None)
    );
    let items = (0..32).map(|n| unreadable(&format!("l{n}"))).collect();
    docked_answer(&mut screen, first.tag, page(items, Some("c1"), "1"));

    let heading = "Lane notices to check · 32 shown, more to show";
    screen.get_by_label(heading);
    assert!(screen.query_by_label(&line("l0")).is_none(), "folded first");
    press(&mut screen, heading);
    screen.get_by_label(&line("l0"));
    press(&mut screen, "Show more");
    let second = record_read(&mut screen);
    assert_eq!(second.cursor.as_deref(), Some("c1"));
    docked_answer(
        &mut screen,
        second.tag,
        page(vec![unreadable("l32")], None, "1"),
    );

    screen.get_by_label("Lane notices to check · 33 shown");
    screen.get_by_label(&line("l0"));
    screen.get_by_label(&line("l32"));
    assert!(screen.query_by_label("Show more").is_none());
    assert!(record_reads(&mut screen).is_empty());
}

// Given: a page of 32 records of which no value can be shown, with a further page
// When: the board is drawn and the fold opened
// Then: it is not mistaken for an empty list: every record is drawn and more can be asked for
#[test]
fn a_page_of_records_with_nothing_to_show_is_not_an_empty_list() {
    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    docked_answer(
        &mut screen,
        first.tag,
        page((0..32).map(|_| anonymous()).collect(), Some("c1"), "1"),
    );
    press(
        &mut screen,
        "Lane notices to check · 32 shown, more to show",
    );

    let drawn = screen
        .query_all_by_label(
            "a lane: unknown kind — cannot be read by this version; state unknown; \
             no receipt marker",
        )
        .count();
    assert_eq!(drawn, 32);
    screen.get_by_label("Show more");
}

// Given: a first page with a further one
// When: the further page is refused, or is of another listing
// Then: what was held and its cursor are dropped, the failure is said, nothing is read by
//       itself, and Retry reads from the first page
#[test]
fn a_further_page_that_does_not_fit_drops_the_list_until_retried() {
    for refused in [true, false] {
        let mut screen = shown("lead", None);
        let first = record_read(&mut screen);
        docked_answer(
            &mut screen,
            first.tag,
            page(vec![unreadable("l0")], Some("c1"), "1"),
        );
        press(&mut screen, "Lane notices to check · 1 shown, more to show");
        press(&mut screen, "Show more");
        let second = record_read(&mut screen);
        let (reply, reason) = if refused {
            (
                FeatureReply::Query(Err(FeatureError::new("the cursor is stale"))),
                "the cursor is stale",
            )
        } else {
            (
                page(vec![unreadable("l1")], None, "2"),
                "the list changed while it was read",
            )
        };
        docked_answer(&mut screen, second.tag, reply);

        screen.get_by_label(&format!("Could not read lane notices to check: {reason}"));
        assert!(screen.query_by_label(&line("l0")).is_none());
        assert!(screen.query_by_label(&line("l1")).is_none());
        assert!(screen.query_by_label("Show more").is_none());
        assert!(record_reads(&mut screen).is_empty(), "{reason}");

        press(&mut screen, "Retry");
        assert_eq!(record_read(&mut screen).cursor, None);
    }
}

// Given: the selected thread is itself a lane
// When: its lane, then a lane unrelated to it, is announced as changed
// Then: only its own lane makes the records be read again
#[test]
fn a_change_of_the_selected_lane_reads_the_records_again() {
    let mut screen = shown("thread-l1", Some(("thread-l1", "lead")));
    let first = record_read(&mut screen);
    docked_answer(&mut screen, first.tag, page(Vec::new(), None, "1"));

    screen
        .state_mut()
        .feature
        .event(&lane_changed(lane_on_thread("l2", "thread-l2", 3)));
    assert!(record_reads(&mut screen).is_empty());
    screen
        .state_mut()
        .feature
        .event(&lane_changed(lane_on_thread("l1", "thread-l1", 4)));
    assert_eq!(record_read(&mut screen).thread, "thread-l1");
}

// Given: a read of the records of one thread on its way
// When: another thread is selected before its answer arrives
// Then: the records of the new thread are read and the late answer is not shown
#[test]
fn an_answer_for_the_thread_left_is_not_shown() {
    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);

    screen.state_mut().selection.thread = Some(ThreadId::new("other").unwrap());
    let other = record_read(&mut screen);
    assert_eq!(other.thread, "other");
    docked_answer(
        &mut screen,
        first.tag,
        page(vec![unreadable("l0")], None, "1"),
    );
    assert!(!fold_drawn(&screen));
    docked_answer(&mut screen, other.tag, page(Vec::new(), None, "1"));
    assert!(!fold_drawn(&screen));
}

// Given: the records read
// When: the connection is replaced, then a command of the tab has been applied
// Then: each reads them again from the first page
#[test]
fn a_new_connection_and_a_command_read_the_records_again() {
    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    docked_answer(
        &mut screen,
        first.tag,
        page(vec![unreadable("l0")], None, "1"),
    );

    screen.state_mut().feature.reset();
    let reconnected = record_read(&mut screen);
    assert_eq!(reconnected.cursor, None);
    assert!(!fold_drawn(&screen), "the old list is dropped");
    docked_answer(&mut screen, reconnected.tag, page(Vec::new(), None, "1"));

    screen.state_mut().feature.refresh_after_command();
    assert_eq!(record_read(&mut screen).cursor, None);
}

// Given: a read of the records on its way
// When: several things ask for them again before it is answered
// Then: nothing more is sent, and exactly one read follows the answer
#[test]
fn asks_made_during_a_read_send_one_read_after_it() {
    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    docked_answer(
        &mut screen,
        first.tag,
        page(vec![unreadable("l0")], None, "1"),
    );
    press(&mut screen, "Lane notices to check · 1 shown");
    press(&mut screen, "Check again");
    let again = record_read(&mut screen);

    press(&mut screen, "Check again");
    for revision in [4, 5] {
        screen
            .state_mut()
            .feature
            .event(&lane_changed(lane_on_thread("l1", "thread-l1", revision)));
    }
    assert!(record_reads(&mut screen).is_empty());

    docked_answer(
        &mut screen,
        again.tag,
        page(vec![unreadable("l0")], None, "1"),
    );
    let after = record_read(&mut screen);
    docked_answer(
        &mut screen,
        after.tag,
        page(vec![unreadable("l0")], None, "1"),
    );
    assert!(record_reads(&mut screen).is_empty());
}

// Given: a thread that manages no lane
// When: its first read is on its way, then answered with no record, with a record, or refused
// Then: the fold is hidden only for the empty answer
#[test]
fn the_fold_is_hidden_only_once_the_list_is_known_to_be_empty() {
    const READING: &str = "Reading lane notices to check…";
    const NO_LANES: &str = "This thread manages no lanes.";

    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    screen.get_by_label(READING);
    docked_answer(&mut screen, first.tag, page(Vec::new(), None, "1"));
    assert!(screen.query_by_label(READING).is_none());
    assert!(!fold_drawn(&screen));

    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    docked_answer(
        &mut screen,
        first.tag,
        page(vec![unreadable("l0")], None, "1"),
    );
    screen.get_by_label("Lane notices to check · 1 shown");
    screen.get_by_label(NO_LANES);

    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    docked_answer(
        &mut screen,
        first.tag,
        FeatureReply::Query(Err(FeatureError::new("the core went away"))),
    );
    screen.get_by_label("Could not read lane notices to check: the core went away");
    screen.get_by_label("Retry");
}

// Given: a record of every reason, state and receipt, and of each kind of withdrawal record
// When: the fold is opened
// Then: each line says what was observed, without claiming a delivery outcome
#[test]
fn each_record_says_what_was_observed() {
    let mut held = notice("l1", "unknown_kind", "pending", "not_received");
    held["issue"]["payload"]["kind"] = json!("future_kind");
    held["issue"]["payload"]["instruction_seq"] = json!("1");
    held["issue"]["payload"]["holds_back_instructions"] = json!(true);
    let withdrawn = |count: u32, cause: &str, notice: Value| {
        json!({"lane_id": "l7", "issue": {"type": "instructions_withdrawn", "payload": {
            "withdrawn_instructions": count, "cause": cause, "change_revision": "4",
            "recorded_at": "1", "notice": notice}}})
    };
    let items = vec![
        held,
        anonymous(),
        notice("l2", "mismatch", "acknowledged", "received"),
        notice("l3", "stale_revision", "retired", "received_unproven"),
        notice("l4", "receipt_conflict", "withdrawn", "not_received"),
        notice("l5", "receipt_unproven", "pending", "received_unproven"),
        withdrawn(1, "management_change", json!({"type": "not_yet"})),
        withdrawn(2, "update_closed_lane", json!({"type": "sent"})),
        withdrawn(
            3,
            "update_earlier_management",
            json!({"type": "unreachable", "payload": {"reason": "the lead is gone"}}),
        ),
        json!({"lane_id": "l8", "issue": {"type": "unreadable_withdrawal_record",
            "payload": {}}}),
    ];
    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    docked_answer(&mut screen, first.tag, page(items, None, "1"));
    press(&mut screen, "Lane notices to check · 10 shown");

    for line in [
        "These lane notices are kept, but this version cannot read them, cannot match them to \
         their record, or cannot prove they were received. A notice is listed only while the \
         current checks still find one of these problems.",
        "l1: future_kind #1 — of a kind this version does not know; waiting; no receipt marker; \
         oldest pending instruction; more pending",
        "a lane: unknown kind — cannot be read by this version; state unknown; no receipt marker",
        "l2: ready — does not match its record; acknowledged; received",
        "l3: ready — from an earlier management of the lane; retired; receipt unproven",
        "l4: ready — its receipt id is held by another notice; withdrawn; no receipt marker",
        "l5: ready — its receipt cannot be proven; waiting; receipt unproven",
        "l7: 1 undelivered instructions withdrawn (management change) at revision 4; \
         notice not yet sent",
        "l7: 2 undelivered instructions withdrawn (update of a closed lane) at revision 4; \
         notice sent",
        "l7: 3 undelivered instructions withdrawn (update of an earlier management) at \
         revision 4; notice could not be sent: the lead is gone",
        "l8: a withdrawal record this version cannot read",
    ] {
        screen.get_by_label(line);
    }
}

// Given: two pages read
// When: they are checked again
// Then: both pages are read again, the second with the new listing's cursor, and no more
#[test]
fn a_refresh_reads_the_pages_already_shown_again() {
    let mut screen = shown("lead", None);
    let first = record_read(&mut screen);
    docked_answer(
        &mut screen,
        first.tag,
        page(vec![unreadable("l0")], Some("c1"), "1"),
    );
    press(&mut screen, "Lane notices to check · 1 shown, more to show");
    press(&mut screen, "Show more");
    let second = record_read(&mut screen);
    docked_answer(
        &mut screen,
        second.tag,
        page(vec![unreadable("l1")], None, "1"),
    );

    press(&mut screen, "Check again");
    let again = record_read(&mut screen);
    assert_eq!(again.cursor, None);
    docked_answer(
        &mut screen,
        again.tag,
        page(vec![unreadable("l0")], Some("c2"), "2"),
    );
    let rest = record_read(&mut screen);
    assert_eq!(rest.cursor.as_deref(), Some("c2"));
    docked_answer(
        &mut screen,
        rest.tag,
        page(vec![unreadable("l2")], None, "2"),
    );

    screen.get_by_label("Lane notices to check · 2 shown");
    screen.get_by_label(&line("l0"));
    screen.get_by_label(&line("l2"));
    assert!(screen.query_by_label(&line("l1")).is_none());
    assert!(record_reads(&mut screen).is_empty());
}
