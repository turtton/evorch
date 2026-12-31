use super::*;
use providers::ToolResultContent;

fn text(role: Role, body: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: body.into() }],
    }
}

fn user(body: &str) -> Message {
    text(Role::User, body)
}

fn assistant(body: &str) -> Message {
    text(Role::Assistant, body)
}

fn call(id: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "shell".into(),
            input: serde_json::json!({}),
        }],
    }
}

fn result(id: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text { text: "ok".into() }],
            is_error: false,
        }],
    }
}

fn pin(chain: &str, position: usize) -> crate::RoutePinRecord {
    crate::RoutePinRecord {
        chain: chain.into(),
        position,
        profile: "claude".into(),
        model: String::new(),
        attributes: config::ModelAttributes::default(),
    }
}

fn first_end(position: usize) -> crate::RoutePinRecord {
    pin("@first-sdk-end", position)
}

fn calls(entries: &[(&str, &str, serde_json::Value)]) -> Message {
    Message {
        role: Role::Assistant,
        content: entries
            .iter()
            .map(|(id, name, input)| ContentBlock::ToolUse {
                id: (*id).into(),
                name: (*name).into(),
                input: input.clone(),
            })
            .collect(),
    }
}

fn answer(id: &str, is_error: bool) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: id.into(),
            content: vec![ToolResultContent::Text { text: "out".into() }],
            is_error,
        }],
    }
}

fn finish(id: &str) -> (&str, &str, serde_json::Value) {
    (id, "finish", serde_json::json!({"result": "all done"}))
}

fn read(id: &str) -> (&str, &str, serde_json::Value) {
    (id, "read", serde_json::json!({"path": "a"}))
}

fn finished(tail: Vec<Message>) -> Vec<Message> {
    let mut history = vec![user("goal")];
    history.extend(tail);
    history
}

// Given: histories that end in the whole batch of a successful finish: alone, beside a read, and
//        with the later calls of the batch closed as not executed
// When: the finish is proved
// Then: each names its batch and proves the end of the turn, for a Done record alone
#[test]
fn a_whole_batch_closed_by_its_own_finish_proves_the_end_of_the_turn() {
    for (what, history, batch_at) in [
        (
            "finish alone",
            finished(vec![
                calls(&[finish("f")]),
                answer("f", false),
                assistant("all done"),
            ]),
            1,
        ),
        (
            "a read, then finish",
            finished(vec![
                calls(&[read("r"), finish("f")]),
                answer("r", false),
                answer("f", false),
                assistant("all done"),
            ]),
            1,
        ),
        (
            "a later call not executed",
            finished(vec![
                calls(&[finish("f"), read("r")]),
                answer("f", false),
                answer("r", true),
                assistant("all done"),
            ]),
            1,
        ),
    ] {
        assert_eq!(
            finish_batch(&history),
            Some(FinishBatch {
                batch_at,
                end: history.len()
            }),
            "{what}"
        );
        assert_eq!(
            prove_finish_end(&history, "Done"),
            Some(history.len()),
            "{what}"
        );
        for phase in ["Error", "Stopped", "Checkpoint"] {
            assert_eq!(prove_finish_end(&history, phase), None, "{what}: {phase}");
        }
    }
}

// Given: a history that differs from a finished turn by one thing
// When: the finish is proved
// Then: nothing is proved
#[test]
fn anything_short_of_a_whole_finished_batch_proves_nothing() {
    let done = || assistant("all done");
    let one = || calls(&[finish("f")]);
    for (what, tail) in [
        (
            "the finish failed, the same text follows",
            vec![one(), answer("f", true), done()],
        ),
        (
            "another text than the result",
            vec![one(), answer("f", false), assistant("something else")],
        ),
        (
            "a repeated call ID",
            vec![calls(&[finish("f"), read("f")]), answer("f", false), done()],
        ),
        (
            "a repeated result",
            vec![one(), answer("f", false), answer("f", false), done()],
        ),
        (
            "a result of no call",
            vec![one(), answer("f", false), answer("x", false), done()],
        ),
        (
            "a call with no result",
            vec![calls(&[finish("f"), read("r")]), answer("f", false), done()],
        ),
        (
            "an input between the results",
            vec![
                calls(&[read("r"), finish("f")]),
                answer("r", false),
                user("wait"),
                answer("f", false),
                done(),
            ],
        ),
        (
            "an input after the final text",
            vec![one(), answer("f", false), done(), user("more")],
        ),
        (
            "two successful finishes",
            vec![
                calls(&[finish("f"), finish("g")]),
                answer("f", false),
                answer("g", false),
                done(),
            ],
        ),
        (
            "no finish",
            vec![calls(&[read("r")]), answer("r", false), done()],
        ),
        ("no final text", vec![one(), answer("f", false)]),
        (
            "two texts",
            vec![
                one(),
                answer("f", false),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Text {
                            text: "all done".into(),
                        },
                        ContentBlock::Text {
                            text: "all done".into(),
                        },
                    ],
                },
            ],
        ),
    ] {
        let history = finished(tail);
        assert_eq!(finish_batch(&history), None, "{what}");
        assert_eq!(prove_finish_end(&history, "Done"), None, "{what}");
    }
}

// Given: a saved history ending in a plain assistant message, with and without the recorded end
// When: the completion is proved
// Then: only the exact recorded end of a history that ends in an assistant message without a
//       tool call proves it, as a position without System
#[test]
fn completion_is_proved_only_by_the_recorded_end_of_a_plain_assistant_message() {
    let saved = vec![text(Role::System, "rules"), user("goal"), assistant("done")];
    assert_eq!(prove_completion(&saved, Some(3)), Some(2));
    assert_eq!(
        prove_completion(&saved, None),
        None,
        "Done alone proves nothing"
    );
    assert_eq!(prove_completion(&saved, Some(2)), None);
    let ends_in_call = vec![user("goal"), call("a")];
    assert_eq!(prove_completion(&ends_in_call, Some(2)), None);
    let ends_in_user = vec![user("goal"), assistant("done"), user("more")];
    assert_eq!(prove_completion(&ends_in_user, Some(3)), None);
}

// Given: a proof of completion and histories that agree and disagree with it
// When: it is checked again after the restore
// Then: it holds only when the place still ends a turn
#[test]
fn a_proof_of_completion_must_still_name_a_plain_assistant_message() {
    let history = vec![
        text(Role::System, "rules"),
        user("goal"),
        assistant("done"),
        user("next"),
        call("a"),
        result("a"),
    ];
    assert!(completion_holds(&history, 2));
    assert!(!completion_holds(&history, 0));
    assert!(!completion_holds(&history, 1), "the purpose is no turn end");
    assert!(
        !completion_holds(&history, 4),
        "the call is no completed turn"
    );
    assert!(!completion_holds(&history, 9));
}

// Given: runs whose first SDK answer is, and is not, in the saved history
// When: the pins are checked
// Then: every recorded end must be a place the history has with an assistant message, and a
//       history with no recorded end proves nothing
#[test]
fn the_first_sdk_answer_must_be_in_the_saved_history() {
    let saved = vec![user("goal"), assistant("a0"), user("x"), assistant("a1")];
    assert!(first_answer_saved(&saved, &[first_end(2)]));
    assert!(first_answer_saved(&saved, &[first_end(4)]));
    assert!(
        !first_answer_saved(&saved, &[first_end(3)]),
        "a user message"
    );
    assert!(
        !first_answer_saved(&saved, &[first_end(5)]),
        "beyond the history"
    );
    assert!(!first_answer_saved(&saved, &[first_end(0)]));
    assert!(!first_answer_saved(&saved, &[]));
    assert!(!first_answer_saved(&saved, &[pin("@backend", 2)]));
    assert!(!first_answer_saved(&saved, &[first_end(2), first_end(3)]));
    let interrupted = vec![user("goal"), assistant("a0"), user("x")];
    assert!(!first_answer_saved(&interrupted, &[first_end(4)]));
}

// Given: a history with a purpose, a proof of completion and a checkpoint end
// When: the carry start is computed
// Then: it is the latest of the three, never before the message after the purpose
#[test]
fn the_carry_starts_at_the_latest_of_the_proof_the_checkpoint_and_the_purpose() {
    let history = vec![
        text(Role::System, "rules"),
        user("goal"),
        assistant("a"),
        user("b"),
        assistant("c"),
        user("d"),
    ];
    assert_eq!(carry_start(&history, None, None), 2);
    assert_eq!(carry_start(&history, None, Some(2)), 3);
    assert_eq!(carry_start(&history, Some(4), Some(2)), 4);
    assert_eq!(carry_start(&history, Some(3), Some(4)), 5);
    assert_eq!(carry_start(&history, Some(1), None), 2);
}

// Given: histories ending in several shapes
// When: the current input's start is computed
// Then: it follows the last assistant message and the last tool result, and never precedes the
//       carry start (a checkpoint can cover the last user message)
#[test]
fn the_current_input_starts_after_the_last_assistant_message_and_result() {
    let tool = vec![
        user("goal"),
        assistant("a"),
        user("x"),
        call("a"),
        result("a"),
        user("y"),
        call("b"),
        result("b"),
        user("z"),
    ];
    assert_eq!(raw_from(&tool, 1), 8);
    let after_call = vec![
        user("goal"),
        assistant("a"),
        user("x"),
        call("a"),
        user("y"),
        result("a"),
    ];
    assert_eq!(
        raw_from(&after_call, 1),
        6,
        "the input between a call and its result is carried"
    );
    let covered = vec![user("goal"), assistant("a"), user("x"), user("y")];
    assert_eq!(
        raw_from(&covered, 4),
        4,
        "a checkpoint that covers the input"
    );
    assert!(!input_follows(&covered, 4));
    assert!(input_follows(&covered, 2));
    let mixed = vec![user("goal"), assistant("a"), user("x"), assistant("b")];
    assert_eq!(raw_from(&mixed, 1), 4);
    assert!(!input_follows(&mixed, 4));
}

// Given: an accepted input at a place of the history
// When: the correlation is checked after it moved, changed or was covered
// Then: only the same text at the same place, not before the current input's start, is found
#[test]
fn the_accepted_input_must_be_where_the_host_put_it() {
    let history = vec![
        text(Role::System, "rules"),
        user("goal"),
        assistant("a"),
        user("x"),
        user("y"),
    ];
    let input = |position: usize, body: &str| AcceptedInput {
        prompt_id: "p".into(),
        position,
        text_digest: AcceptedInput::digest_of(body),
    };
    assert!(input_in_place(&history, &input(2, "x"), 3));
    assert!(input_in_place(&history, &input(3, "y"), 3));
    assert!(
        !input_in_place(&history, &input(3, "x"), 3),
        "another place"
    );
    assert!(
        !input_in_place(&history, &input(2, "other"), 3),
        "another text"
    );
    assert!(
        !input_in_place(&history, &input(1, "a"), 3),
        "an assistant message"
    );
    assert!(
        !input_in_place(&history, &input(9, "x"), 3),
        "no such place"
    );
    assert!(
        !input_in_place(&history, &input(2, "x"), 4),
        "before the current input's start"
    );
}

// Given: the words every refusal says
// When: they are read
// Then: none tells the user to type /continue, and each says that nothing was sent
#[test]
fn no_refusal_names_the_retired_continue_command_and_each_says_nothing_was_sent() {
    let all = [
        BLOCKED.to_owned(),
        RELEASING.to_owned(),
        NEW_RUN.to_owned(),
        UNCONFIRMED_CONTINUE.to_owned(),
        first_request_unproven(false),
        first_request_unproven(true),
        FIRST_ANSWER_UNSAVED.to_owned(),
        inconsistent("detail"),
        no_input_follows("run"),
        does_not_fit("run", 1, 2),
        refused_summary("run", "stop_unconfirmed", " guidance", true),
    ];
    for reason in all {
        assert!(!reason.contains("/continue"), "{reason}");
        assert!(reason.contains("nothing was sent"), "{reason}");
    }
    let confirm = "press Continue with an empty composer on the root";
    assert!(refused_summary("run", "e", "", true).contains(confirm));
    assert!(!refused_summary("run", "e", "", false).contains(confirm));
}

// Given: each reason a lead input did not continue its lane root
// When: the lead reads the report's preview
// Then: why, what was sent and what to do next are within it
#[test]
fn each_lane_report_says_why_and_what_next_within_the_preview() {
    use LaneContinuationFailure::{NotReceived, Refused, StopUnconfirmed, StopUnreadable};
    for (failure, why, next) in [
        (
            StopUnconfirmed,
            "not confirmed stopped",
            "send the input again",
        ),
        (StopUnreadable, "cannot be read", "send the input again"),
        (NotReceived, "was not received", "send it again"),
        (
            Refused,
            "was refused",
            "send the input again or open a new lane",
        ),
    ] {
        let summary = failure.summary();
        let preview = &summary[..summary.len().min(256)];
        assert!(preview.contains(why), "{summary}");
        assert!(preview.contains("nothing was sent"), "{summary}");
        assert!(preview.contains(next), "{summary}");
    }
}

// Given: a refusal before and after the input's receipt was committed
// When: it is classified
// Then: an input that was received is never reported as not received
#[test]
fn a_refusal_is_classified_by_the_receipt_first() {
    use providers::provider::claude_agent_sdk::{STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG};
    let classify = LaneContinuationFailure::classify;
    for reason in ["anything", STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG] {
        assert_eq!(
            classify(false, reason),
            LaneContinuationFailure::NotReceived
        );
    }
    assert_eq!(
        classify(true, &inconsistent("its lane receipt cannot be read")),
        LaneContinuationFailure::Refused
    );
    assert_eq!(
        classify(true, &format!("refused: {STOP_UNCONFIRMED_TAG}")),
        LaneContinuationFailure::StopUnconfirmed
    );
    assert_eq!(
        classify(true, &format!("refused: {STOP_UNREADABLE_TAG}")),
        LaneContinuationFailure::StopUnreadable
    );
}

// Given: the reasons a woken lane root ends with
// When: they are read
// Then: a received input stays in the conversation, and one not received is said to be so
#[test]
fn the_end_of_a_woken_lane_root_says_whether_its_input_was_received() {
    let received = refused_lane_input("run", "a fault", "");
    assert!(received.contains("The lane input stays in this conversation"));
    assert!(!received.contains("was not received"), "{received}");
    let lost = lane_input_not_received("run");
    assert!(lost.contains("was not received"), "{lost}");
    assert!(!lost.contains("stays in this conversation"), "{lost}");
    for reason in [&received, &lost] {
        assert!(reason.contains("no tool was run again"), "{reason}");
    }
}

fn checkpoint(id: &str) -> CompactionCheckpoint {
    CompactionCheckpoint {
        id: id.into(),
        summary: user(id),
        range: (1, 2),
        protects_history: false,
        sdk_projection: None,
    }
}

// Given: the checkpoints of a run
// When: the place of a started boundary's checkpoint is asked
// Then: the latest is given, one the host did not commit is none, and one a later checkpoint
//       follows is refused
#[test]
fn the_checkpoint_of_a_started_boundary_is_the_latest_or_none() {
    let saved = [checkpoint("first"), checkpoint("second")];
    assert_eq!(aborted_checkpoint(&saved, "second"), Ok(Some(1)));
    assert_eq!(aborted_checkpoint(&saved, "third"), Ok(None));
    assert_eq!(aborted_checkpoint(&[], "first"), Ok(None));
    assert!(aborted_checkpoint(&saved, "first").is_err());
}

// Given: a context with two checkpoints
// When: the latest is set aside from a working copy, a new one applied and the set-aside one put
//       back
// Then: only the latest can be set aside, and it stands before the new one
#[test]
fn a_set_aside_checkpoint_is_put_back_before_the_new_one() {
    let mut context = AgentContext::new(crate::RunId::new(1), crate::Role::Worker);
    for text in ["purpose", "answer", "input"] {
        context.push_user(text);
    }
    context.apply_checkpoint(checkpoint("first"));
    context.apply_checkpoint(checkpoint("aborted"));
    let mut copy = context.clone();
    assert_eq!(copy.set_aside_checkpoint(0), None);
    let aside = copy.set_aside_checkpoint(1).unwrap();
    assert_eq!(copy.latest_checkpoint().unwrap().id, "first");
    copy.apply_checkpoint(checkpoint("new"));
    copy.reinstate_before_latest(aside);
    let ids: Vec<&str> = copy
        .checkpoints()
        .iter()
        .map(|checkpoint| checkpoint.id.as_str())
        .collect();
    assert_eq!(ids, ["first", "aborted", "new"]);
    assert_eq!(context.latest_checkpoint().unwrap().id, "aborted");
}

// Given: the words a refused redo says
// When: the stop is unconfirmed, and when it fails for any other reason
// Then: only the first says the record is unchanged and to press Continue, and neither asks for
//       a message; the second claims nothing about the record or another try
#[test]
fn a_refused_redo_claims_an_unchanged_record_only_for_an_unconfirmed_stop() {
    let stop = refused_redo("run", "stop_unconfirmed", true);
    assert!(stop.contains("record is unchanged"), "{stop}");
    assert!(
        stop.contains("press Continue with an empty composer on the root"),
        "{stop}"
    );
    assert!(!stop.contains("send a message again"), "{stop}");
    assert!(stop.contains("Nothing was sent"), "{stop}");
    let other = refused_redo("run", "the projection does not fit", false);
    assert!(other.contains("the projection does not fit"), "{other}");
    assert!(other.contains("Nothing was sent"), "{other}");
    assert!(other.contains("no tool was run again"), "{other}");
    assert!(!other.contains("unchanged"), "{other}");
    assert!(!other.contains("Continue"), "{other}");
}

// Given: the refusals a parent gets for its finished child
// When: they are read
// Then: each says why and how the parent goes on, and none points at the root's Continue
#[test]
fn a_childs_refusals_send_the_parent_back_and_never_to_continue() {
    let unconfirmed = child_stop_unconfirmed("run-9", "cause=not_recorded: no record.");
    for needle in [
        "run-9",
        "cause=not_recorded",
        "Nothing was sent",
        "Send it again from this parent",
        "start a new run",
    ] {
        assert!(unconfirmed.contains(needle), "{needle}: {unconfirmed}");
    }
    let refused = refused_child_summary("run-9", "the stage refused", " Guidance.");
    for needle in [
        "the stage refused",
        " Guidance.",
        "parent's message stays",
        "nothing was sent for it",
    ] {
        assert!(refused.contains(needle), "{needle}: {refused}");
    }
    for reason in [unconfirmed, refused] {
        assert!(!reason.contains("Continue"), "{reason}");
        assert!(!reason.contains("root"), "{reason}");
    }
}

fn plan(unanswered_first: bool) -> FinishedPlan {
    FinishedPlan {
        phase: FinishedPhase::Error,
        unknown: true,
        completed: None,
        lane: LaneAccept::None,
        redo: None,
        continue_input: None,
        unanswered_first,
    }
}

// Given: histories that hold user input only, and one that holds an answer
// When: the range a finished run's checkpoint takes input from is asked for
// Then: a run whose first request got no adopted answer takes everything after its first input,
//       every other run stops where its current input starts, and a first input alone leaves
//       nothing to deliver
#[test]
fn an_unanswered_first_request_puts_everything_after_the_first_input_into_the_checkpoint() {
    let system = text(Role::System, "rules");
    let one = vec![system.clone(), user("goal"), user("new")];
    let two = vec![system.clone(), user("goal"), user("earlier"), user("new")];
    assert_eq!(bounds(&one, None, &plan(true)), (2, 3));
    assert_eq!(bounds(&two, None, &plan(true)), (2, 4));

    let answered = vec![user("goal"), assistant("done"), user("new")];
    assert_eq!(bounds(&answered, None, &plan(false)), (1, 2));
    assert_eq!(bounds(&two, None, &plan(false)), (2, 2));

    let first_only = vec![system, user("goal")];
    assert!(!delivers_input(&first_only, None, &plan(true)));
    assert!(delivers_input(&one, None, &plan(true)));
    assert!(delivers_input(&answered, None, &plan(false)));
}

// Given: the reason a finished run is blocked, as a lane root's Failed report quotes it
// When: the report's summary is made
// Then: the whole reason, with what to do next, is within the 256 bytes a preview shows
#[test]
fn the_blocked_reason_and_the_way_on_fit_the_report_preview() {
    assert!(BLOCKED.len() <= 219, "{}", BLOCKED.len());
    let summary = storage::lane_delivery::restore_refused_summary("run-x", BLOCKED);
    assert!(summary[..256].contains(BLOCKED), "{summary}");
    assert!(
        UNCONFIRMED_CONTINUE.contains("Press Continue with an empty composer on the root again")
    );
}

/// A history ended by the run's own `finish`, and one ended by a completed text turn.
fn ended_histories() -> (Vec<Message>, Vec<Message>) {
    let by_finish = finished(vec![
        calls(&[finish("f")]),
        answer("f", false),
        assistant("all done"),
    ]);
    let by_text = vec![user("goal"), assistant("answered")];
    (by_finish, by_text)
}

fn held(completed: Option<usize>) -> PendingView {
    PendingView {
        input: AcceptedInput {
            prompt_id: "lane-notification:n".into(),
            position: 2,
            text_digest: String::new(),
        },
        refusal: None,
        unknown: completed.is_none(),
        completed,
    }
}

// Given: a saved history with no proof of its end, one ending a recorded completed turn and one
//        ended by the run's own `finish`, in each finished phase
// When: the completion is proved, and a lead input asks for the settlement with no held mark and
//       with one that does and does not hold a completion point
// Then: the text turn is proven in every phase and the `finish` only for Done; without a mark a
//       lead input gets the point of a Done record alone, and with one the mark's own, whatever
//       the phase is
#[test]
fn a_lead_input_is_settled_by_a_done_end_or_by_the_mark_it_takes_up() {
    let (by_finish, by_text) = ended_histories();
    let unproven = vec![user("goal"), assistant("answered")];
    for phase in ["Done", "Error", "Stopped"] {
        let done = phase == "Done";
        for (what, history, turn_end, completion, settled) in [
            ("no proof", &unproven, None, None, None),
            ("a text turn", &by_text, Some(2), Some(2), done.then_some(2)),
            (
                "the run's finish",
                &by_finish,
                None,
                done.then_some(4),
                done.then_some(4),
            ),
        ] {
            assert_eq!(
                finished_completion(history, turn_end, phase),
                completion,
                "{what}: {phase}"
            );
            assert_eq!(
                lane_settlement(None, history, turn_end, phase),
                settled,
                "{what}: {phase}"
            );
            for mark in [Some(2), None] {
                assert_eq!(
                    lane_settlement(Some(&held(mark)), history, turn_end, phase),
                    mark,
                    "{what}: {phase}: {mark:?}"
                );
            }
        }
    }
}

// Given: the reason a lead input is refused over an unsettled end, as its Failed report quotes it
// When: the report's summary is made
// Then: the whole reason, with what to do next, is within the 256 bytes a preview shows
#[test]
fn the_unsettled_reason_and_the_way_on_fit_the_report_preview() {
    assert!(LANE_UNSETTLED.len() <= 219, "{}", LANE_UNSETTLED.len());
    let summary = storage::lane_delivery::restore_refused_summary("run-x", LANE_UNSETTLED);
    assert!(summary[..256].contains(LANE_UNSETTLED), "{summary}");
}

// Given: the reasons a lane input of a closed lane, or one not proven current, is refused
// When: the report's summary is made of each
// Then: the same
#[test]
fn the_freshness_reasons_fit_the_report_preview() {
    for reason in [LANE_CLOSED, LANE_STALE] {
        assert!(reason.len() <= 219, "{}", reason.len());
        let summary = storage::lane_delivery::restore_refused_summary("run-x", reason);
        assert!(summary[..256].contains(reason), "{summary}");
    }
}
