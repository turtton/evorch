//! Expected values here come from the fixtures' own known IDs and positions, written by
//! hand; no test derives an expectation from the extractor. Fixture shapes follow what the
//! producers serialize (`RunOutput`, the wait response, `AgentMessage`, the `ask_user`
//! result); a negative case is always one change to a fixture that is accepted as it is.

use providers::{ContentBlock, Message, Role, ToolResultContent};
use serde_json::{Value, json};

use super::{
    BOTH_ROUTES, CorrespondenceError, ReplyRoutes, call_values, call_values_routed,
    correspondence_values,
};
use crate::compaction::sdk_result_section::{
    FieldValue, ResultSectionError, render_result_section,
};

const ASSISTANT: usize = 2;
const BIG: usize = 1 << 20;

type Fields = Vec<(String, FieldValue)>;

fn t(value: &str) -> FieldValue {
    FieldValue::Text(value.to_string())
}

fn n(value: u64) -> FieldValue {
    FieldValue::Number(value)
}

fn f(name: &str, value: FieldValue) -> (String, FieldValue) {
    (name.to_string(), value)
}

fn g(fields: Fields) -> FieldValue {
    FieldValue::Group(fields)
}

fn l(items: Vec<FieldValue>) -> FieldValue {
    FieldValue::List(items)
}

fn text(value: impl Into<String>) -> ToolResultContent {
    ToolResultContent::Text { text: value.into() }
}

fn accepted(name: &str, input: &Value, payload: &Value) -> Fields {
    call_values(name, input, false, &[text(payload.to_string())])
        .unwrap_or_else(|detail| panic!("{name} was refused: {detail}"))
        .unwrap_or_else(|| panic!("{name} gave no values"))
        .fields
}

fn accepted_text(name: &str, input: &Value, payload: &str) -> Fields {
    call_values(name, input, false, &[text(payload)])
        .unwrap_or_else(|detail| panic!("{name} was refused: {detail}"))
        .unwrap_or_else(|| panic!("{name} gave no values"))
        .fields
}

type Mutation<'a> = (&'a str, &'a dyn Fn(&mut Value));

/// The valid fixture is accepted as written; every mutation of it is refused.
fn refuse_each(name: &str, input: &Value, valid: &Value, cases: &[Mutation<'_>]) {
    accepted(name, input, valid);
    for (label, mutate) in cases {
        let mut payload = valid.clone();
        mutate(&mut payload);
        let outcome = call_values(name, input, false, &[text(payload.to_string())]);
        assert!(
            outcome.is_err(),
            "{name}: {label} must be refused, got {outcome:?}"
        );
    }
}

fn drop_key(value: &mut Value, parent: &str, key: &str) {
    value
        .pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| panic!("no object at {parent:?}"))
        .remove(key)
        .unwrap_or_else(|| panic!("no key {key:?} at {parent:?}"));
}

// ---------------------------------------------------------------------------------------
// delegate
// ---------------------------------------------------------------------------------------

fn delegate_args(background: Value) -> Value {
    json!({"target": {"role": "worker"}, "prompt": "p", "background": background})
}

fn finished_child() -> Value {
    json!({
        "run_id": "run-9", "phase": "done", "status": "completed", "output": "body",
        "output_ref": "out-v1-sha256:abc", "output_bytes": 4, "turn_generation": 3,
        "reason": null, "continuable": true,
        "needs_user_input": false, "has_pending_question": false,
        "output_truncated": false, "reason_truncated": false
    })
}

// Given: a foreground delegate whose result is a finished child's snapshot
// When: the values are extracted
// Then: the child's run ID, turn generation and (ref, bytes) pair are kept, and each
//       one-sided, empty or mistyped form of that pair is refused
#[test]
fn a_foreground_delegate_keeps_its_child_and_output_reference() {
    let args = delegate_args(json!(false));
    assert_eq!(
        accepted("delegate", &args, &finished_child()),
        vec![
            f("run_id", t("run-9")),
            f("turn_generation", n(3)),
            f("output_ref", t("out-v1-sha256:abc")),
            f("output_bytes", n(4)),
        ]
    );
    refuse_each(
        "delegate",
        &args,
        &finished_child(),
        &[
            ("a ref without bytes", &|v| {
                drop_key(v, "", "output_bytes");
            }),
            ("bytes without a ref", &|v| {
                drop_key(v, "", "output_ref");
            }),
            ("an empty ref", &|v| v["output_ref"] = json!("")),
            ("a blank ref", &|v| v["output_ref"] = json!(" \t ")),
            ("a numeric ref", &|v| v["output_ref"] = json!(7)),
            ("a textual byte count", &|v| v["output_bytes"] = json!("4")),
            ("a null generation", &|v| v["turn_generation"] = json!(null)),
            ("no run ID", &|v| {
                drop_key(v, "", "run_id");
            }),
            ("a run ID that is not one", &|v| {
                v["run_id"] = json!("child-9")
            }),
            ("an empty run ID", &|v| v["run_id"] = json!("")),
        ],
    );
    let no_turn: Value = {
        let mut child = finished_child();
        drop_key(&mut child, "", "turn_generation");
        child
    };
    assert_eq!(
        accepted("delegate", &args, &no_turn),
        vec![
            f("run_id", t("run-9")),
            f("output_ref", t("out-v1-sha256:abc")),
            f("output_bytes", n(4)),
        ]
    );
}

// Given: an unfinished child's phase-only snapshot, and the same carrying a completed ref
// When: the values are extracted
// Then: the run ID alone is kept; a completed ref or turn on an unfinished snapshot is
//       refused, and none is required of it
#[test]
fn a_phase_only_delegate_snapshot_gets_no_completed_reference() {
    let args = delegate_args(json!(false));
    let phase_only = json!({
        "run_id": "run-9", "phase": "running",
        "needs_user_input": false, "has_pending_question": false
    });
    assert_eq!(
        accepted("delegate", &args, &phase_only),
        vec![f("run_id", t("run-9"))]
    );
    refuse_each(
        "delegate",
        &args,
        &phase_only,
        &[
            ("a completed ref on a phase-only snapshot", &|v| {
                v["output_ref"] = json!("out-v1-sha256:abc");
                v["output_bytes"] = json!(4);
            }),
            ("a turn generation on a phase-only snapshot", &|v| {
                v["turn_generation"] = json!(1);
            }),
        ],
    );
}

// Given: background delegates, and one whose `background` is null
// When: the values are extracted
// Then: a background success is the run ID text as a whole and nothing else (C1); the null
//       is read as omitted, so that call is foreground and its object result is accepted
#[test]
fn background_text_is_the_run_id_and_null_background_is_foreground() {
    let background = delegate_args(json!(true));
    assert_eq!(
        accepted_text("delegate", &background, "run-12"),
        vec![f("run_id", t("run-12"))]
    );
    for (label, body) in [
        ("trailing line break", "run-12\n"),
        ("an object", "{\"run_id\":\"run-12\"}"),
        ("a bare number", "12"),
        ("empty", ""),
    ] {
        assert!(
            call_values("delegate", &background, false, &[text(body)]).is_err(),
            "a background result with {label} is refused"
        );
    }

    let null_background = delegate_args(json!(null));
    assert_eq!(
        accepted("delegate", &null_background, &finished_child())[0],
        f("run_id", t("run-9"))
    );
    assert!(
        call_values("delegate", &null_background, false, &[text("run-12")]).is_err(),
        "a null background is foreground, whose result is an object"
    );
    assert!(
        call_values(
            "delegate",
            &delegate_args(json!("yes")),
            false,
            &[text("run-12")]
        )
        .is_err(),
        "a background that is not a boolean cannot have produced a success"
    );
}

fn interrupted_delegate() -> Value {
    json!({
        "run_id": "run-9", "phase": "running",
        "needs_user_input": true, "has_pending_question": true,
        "inbox_ready": true,
        "messages": [{"not": "looked at"}],
        "user_input_ready": false,
        "answer_ready": true, "question_ids": ["a-1"],
        "attention_question_ids": ["q-1", "q-2"],
        "events": [
            {"kind": "question", "question_id": "q-1"},
            {"kind": "question", "question_id": "q-2"},
            {"kind": "answer_ready", "question_id": "a-1"},
            {"kind": "shell", "job_id": "job-3", "call_id": "call-sh"},
            {"kind": "message", "message_id": "msg-77", "run_id": "run-2"}
        ],
        "shell_jobs": [{"job_id": "job-3", "call_id": "call-sh", "exit_code": 0, "is_error": false, "content": "x"}]
    })
}

// Given: a delegate interrupted by questions, an answer and a finished shell job, with a
//        `messages` array that a delegate does not deliver
// When: the values are extracted
// Then: the questions, answer and shell job are kept on the wait rules and `messages` is not
//       read; a one-sided change to any of them is refused
#[test]
fn an_interrupted_delegate_keeps_questions_answers_and_shell_correspondences() {
    let args = delegate_args(json!(false));
    assert_eq!(
        accepted("delegate", &args, &interrupted_delegate()),
        vec![
            f("run_id", t("run-9")),
            f("asked_question_ids", l(vec![t("q-1"), t("q-2")])),
            f("answered_question_ids", l(vec![t("a-1")])),
            f(
                "shell_jobs",
                l(vec![g(vec![
                    f("job_id", t("job-3")),
                    f("call_id", t("call-sh"))
                ])])
            ),
        ]
    );
    refuse_each(
        "delegate",
        &args,
        &interrupted_delegate(),
        &[
            ("an attention ID that differs", &|v| {
                v["attention_question_ids"][1] = json!("q-3");
            }),
            ("a question event without its attention ID", &|v| {
                v["attention_question_ids"] = json!(["q-1"]);
            }),
            ("an attention ID without its event", &|v| {
                v["events"].as_array_mut().unwrap().remove(1);
            }),
            ("an answer event that differs", &|v| {
                v["events"][2]["question_id"] = json!("a-2");
            }),
            ("an answer list without answer_ready", &|v| {
                drop_key(v, "", "answer_ready");
            }),
            ("answer_ready without answers", &|v| {
                v["question_ids"] = json!([]);
                v["events"].as_array_mut().unwrap().remove(2);
            }),
            ("a shell call that differs", &|v| {
                v["shell_jobs"][0]["call_id"] = json!("call-other");
            }),
            ("a shell call on one side only", &|v| {
                drop_key(v, "/events/3", "call_id");
            }),
            ("a shell job that differs", &|v| {
                v["events"][3]["job_id"] = json!("job-4");
            }),
            ("a shell job without its event", &|v| {
                v["events"].as_array_mut().unwrap().remove(3);
            }),
            ("a repeated question", &|v| {
                v["attention_question_ids"] = json!(["q-1", "q-1"]);
                v["events"][1]["question_id"] = json!("q-1");
            }),
        ],
    );
}

// ---------------------------------------------------------------------------------------
// run_output
// ---------------------------------------------------------------------------------------

fn run_output_result() -> Value {
    json!({
        "run_id": "run-7", "phase": "done", "status": "completed", "output": "result text",
        "output_ref": "out-v1-sha256:0f", "output_bytes": 11, "reason": null,
        "continuable": true
    })
}

// Given: a run_output whose argument writes the run as `run-0007` and whose result says `run-7`
// When: the values are extracted
// Then: they are the same run (C1), and the whole (run, ref, bytes) is kept; a different run,
//       a one-sided ref/bytes pair, an empty or mistyped value are refused
#[test]
fn run_output_matches_the_queried_run_and_keeps_every_reference_value() {
    let expected = vec![
        f("run_id", t("run-7")),
        f("output_ref", t("out-v1-sha256:0f")),
        f("output_bytes", n(11)),
    ];
    assert_eq!(
        accepted(
            "run_output",
            &json!({"run_id": "run-7"}),
            &run_output_result()
        ),
        expected
    );
    assert_eq!(
        accepted(
            "run_output",
            &json!({"run_id": "run-0007"}),
            &run_output_result()
        ),
        expected,
        "the leading zeros read as the same run; the result's own notation is kept"
    );
    let args = json!({"run_id": "run-0007"});
    refuse_each(
        "run_output",
        &args,
        &run_output_result(),
        &[
            ("another run", &|v| v["run_id"] = json!("run-8")),
            ("a ref without bytes", &|v| {
                drop_key(v, "", "output_bytes");
            }),
            ("bytes without a ref", &|v| {
                drop_key(v, "", "output_ref");
            }),
            ("an empty ref", &|v| v["output_ref"] = json!("")),
            ("a blank ref", &|v| v["output_ref"] = json!("\u{a0} ")),
            ("a ref of the wrong type", &|v| {
                v["output_ref"] = json!(["x"])
            }),
            ("a null ref", &|v| v["output_ref"] = json!(null)),
            ("bytes of the wrong type", &|v| {
                v["output_bytes"] = json!(1.5)
            }),
            ("a generation of the wrong type", &|v| {
                v["turn_generation"] = json!("2");
            }),
            ("no run ID", &|v| {
                drop_key(v, "", "run_id");
            }),
        ],
    );
    for (label, bad_args) in [
        (
            "an argument that is not a run ID",
            json!({"run_id": "seven"}),
        ),
        ("no argument", json!({})),
        ("a numeric argument", json!({"run_id": 7})),
    ] {
        assert!(
            call_values(
                "run_output",
                &bad_args,
                false,
                &[text(run_output_result().to_string())]
            )
            .is_err(),
            "{label} cannot have produced this result"
        );
    }
}

// Given: run_output snapshots of a turn in progress, without a reference, and one whose
//        free `output` text looks like a reference
// When: the values are extracted
// Then: a snapshot without ref and bytes is legitimate and gets none; the text is never adopted
#[test]
fn run_output_without_a_reference_gets_none_and_text_is_never_adopted() {
    let args = json!({"run_id": "run-7"});
    let waiting = json!({
        "run_id": "run-7", "phase": "waiting", "status": "turn_completed",
        "output": "out-v1-sha256:zz is a reference, says the text", "turn_generation": 2
    });
    assert_eq!(
        accepted("run_output", &args, &waiting),
        vec![f("run_id", t("run-7")), f("turn_generation", n(2))]
    );
    let running =
        json!({"run_id": "run-7", "phase": "running", "status": "still_running", "output": null});
    assert_eq!(
        accepted("run_output", &args, &running),
        vec![f("run_id", t("run-7"))]
    );
}

// ---------------------------------------------------------------------------------------
// wait
// ---------------------------------------------------------------------------------------

fn snapshot_row(run: &str, status: &str, extra: Value) -> Value {
    let mut row = json!({
        "run_id": run, "phase": "done", "status": status, "output": "o", "reason": null,
        "needs_user_input": false, "has_pending_question": false,
        "output_truncated": false, "reason_truncated": false
    });
    for (key, value) in extra.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn envelope(id: &str, kind: &str, sender: &str, recipient: &str, reply_to: Option<&str>) -> Value {
    let kind = match kind {
        "send" => event_bus::AgentMessageKind::Send,
        "reply" => event_bus::AgentMessageKind::Reply,
        _ => event_bus::AgentMessageKind::Steering,
    };
    let mut value = serde_json::to_value(event_bus::AgentMessage {
        message_id: id.into(),
        sender_run_id: sender.into(),
        recipient_run_id: recipient.into(),
        kind,
        content: "body".into(),
        reply_to: reply_to.map(str::to_string),
    })
    .unwrap();
    value["content"] = json!("bounded body");
    value
}

/// A discovery wait that reports every kind of event at once.
fn rich_wait() -> Value {
    json!({
        "user_input_ready": false,
        "attention_run_ids": ["run-8"],
        "attention_question_ids": ["q-1", "q-2"],
        "completed_run_ids": ["run-5", "run-6", "run-1"],
        "answer_ready": true,
        "question_ids": ["q-9"],
        "runs": [
            snapshot_row("run-5", "completed", json!({"output_ref": "out-v1-sha256:r5", "output_bytes": 4})),
            snapshot_row("run-6", "turn_completed", json!({"output_ref": "out-v1-sha256:r6", "output_bytes": 5, "turn_generation": 2, "phase": "waiting"})),
            {"run_id": "run-8", "phase": "running", "status": "still_running", "output": null, "needs_user_input": true, "has_pending_question": true},
            {"run_id": "run-1", "phase": "done", "status": "completed"}
        ],
        "events": [
            {"kind": "parent_terminated", "run_id": "run-1", "generation": null, "identity": "p1"},
            {"kind": "run_completed", "run_id": "run-5", "generation": 7, "identity": null},
            {"kind": "turn_completed", "run_id": "run-6", "generation": 2, "identity": null},
            {"kind": "lane", "notification_id": "n-1", "identity": "lane:n-1"},
            {"kind": "shell", "job_id": "job-1", "call_id": "call-sh", "identity": "shell:job-1"},
            {"kind": "shell", "job_id": "job-2", "call_id": null, "identity": "shell:job-2"},
            {"kind": "question", "question_id": "q-1", "identity": "question:q-1"},
            {"kind": "question", "question_id": "q-2", "identity": "question:q-2"},
            {"kind": "answer_ready", "question_id": "q-9"},
            {"kind": "message", "message_id": "msg-3", "run_id": "run-6"},
            {"kind": "message", "message_id": "msg-4", "run_id": "run-5"}
        ],
        "shell_jobs": [
            {"job_id": "job-1", "call_id": "call-sh", "exit_code": 0, "is_error": false, "content": "out"},
            {"job_id": "job-2", "call_id": null, "exit_code": 1, "is_error": true, "content": "err"}
        ],
        "messages": [
            envelope("msg-3", "reply", "run-6", "run-1", Some("msg-1")),
            envelope("msg-4", "send", "run-5", "run-1", Some("msg-2"))
        ],
        "status": "ready"
    })
}

fn rich_wait_expected() -> Fields {
    vec![
        f(
            "completions",
            l(vec![
                g(vec![
                    f("run_id", t("run-5")),
                    f("event", t("run_completed")),
                    f("generation", n(7)),
                    f("output_ref", t("out-v1-sha256:r5")),
                    f("output_bytes", n(4)),
                ]),
                g(vec![
                    f("run_id", t("run-6")),
                    f("event", t("turn_completed")),
                    f("generation", n(2)),
                    f("turn_generation", n(2)),
                    f("output_ref", t("out-v1-sha256:r6")),
                    f("output_bytes", n(5)),
                ]),
                g(vec![
                    f("run_id", t("run-1")),
                    f("event", t("parent_terminated")),
                ]),
            ]),
        ),
        f("asked_question_ids", l(vec![t("q-1"), t("q-2")])),
        f("answered_question_ids", l(vec![t("q-9")])),
        f(
            "shell_jobs",
            l(vec![
                g(vec![f("job_id", t("job-1")), f("call_id", t("call-sh"))]),
                g(vec![f("job_id", t("job-2"))]),
            ]),
        ),
        f(
            "messages",
            l(vec![
                g(vec![
                    f("message_id", t("msg-3")),
                    f("kind", t("reply")),
                    f("sender_run_id", t("run-6")),
                    f("recipient_run_id", t("run-1")),
                    f("reply_to", t("msg-1")),
                ]),
                g(vec![
                    f("message_id", t("msg-4")),
                    f("kind", t("send")),
                    f("sender_run_id", t("run-5")),
                    f("recipient_run_id", t("run-1")),
                    f("reply_to", t("msg-2")),
                ]),
            ]),
        ),
    ]
}

// Given: one wait that reports a finished child, a completed turn, a finished parent, two
//        questions, an answer, two shell jobs (one without a launching call), a lane event
//        and two delivered messages (a reply, and a non-reply that carries a reply_to)
// When: the values are extracted
// Then: every ID, generation, ref, pair and reply target is kept as the fixture holds it
#[test]
fn a_wait_keeps_completions_questions_shell_jobs_and_messages() {
    assert_eq!(
        accepted("wait", &json!({}), &rich_wait()),
        rich_wait_expected()
    );
}

// Given: the same wait with one position changed at a time
// When: the values are extracted
// Then: each change that the result's own other positions contradict is refused
#[test]
fn a_wait_refuses_each_one_sided_change() {
    let args = json!({});
    refuse_each(
        "wait",
        &args,
        &rich_wait(),
        &[
            ("an event for a run runs[] lacks", &|v| {
                v["events"][1]["run_id"] = json!("run-55");
            }),
            ("a completed ID runs[] lacks", &|v| {
                v["completed_run_ids"][0] = json!("run-55");
            }),
            ("a completed ID that is not a run ID", &|v| {
                v["completed_run_ids"][0] = json!("five");
            }),
            ("a completed ID listed twice", &|v| {
                v["completed_run_ids"] = json!(["run-5", "run-5"]);
            }),
            ("a run shown twice", &|v| {
                let row = v["runs"][0].clone();
                v["runs"].as_array_mut().unwrap().push(row);
            }),
            ("two completion events for one run", &|v| {
                let event = v["events"][1].clone();
                v["events"].as_array_mut().unwrap().push(event);
            }),
            ("an event generation that differs from the turn", &|v| {
                v["events"][2]["generation"] = json!(3);
            }),
            ("a generation of the wrong type", &|v| {
                v["events"][1]["generation"] = json!("7");
            }),
            ("a snapshot ref without bytes", &|v| {
                drop_key(v, "/runs/0", "output_bytes");
            }),
            ("a snapshot ref that is empty", &|v| {
                v["runs"][1]["output_ref"] = json!("");
            }),
            ("a snapshot ref that is blank", &|v| {
                v["runs"][1]["output_ref"] = json!("  ");
            }),
            ("a still-running run listed as completed", &|v| {
                v["completed_run_ids"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!("run-8"));
            }),
            ("a run row without its ID", &|v| {
                drop_key(v, "/runs/2", "run_id");
            }),
            ("an event without its run", &|v| {
                drop_key(v, "/events/1", "run_id");
            }),
            ("an event that is not an object", &|v| {
                v["events"][3] = json!("lane")
            }),
            ("an event without a kind", &|v| {
                drop_key(v, "/events/3", "kind");
            }),
            ("a question event with another ID", &|v| {
                v["events"][7]["question_id"] = json!("q-7");
            }),
            ("a question missing from the attention list", &|v| {
                v["attention_question_ids"] = json!(["q-1"]);
            }),
            ("a question event without its ID", &|v| {
                drop_key(v, "/events/6", "question_id");
            }),
            ("an answer event with another ID", &|v| {
                v["events"][8]["question_id"] = json!("q-8");
            }),
            ("answers without answer_ready", &|v| {
                drop_key(v, "", "answer_ready");
            }),
            ("answer_ready that is false", &|v| {
                v["answer_ready"] = json!(false)
            }),
            ("a shell event with another job", &|v| {
                v["events"][4]["job_id"] = json!("job-9");
            }),
            ("a shell job whose call differs", &|v| {
                v["shell_jobs"][0]["call_id"] = json!("call-other");
            }),
            ("a shell call present only in the job", &|v| {
                v["shell_jobs"][1]["call_id"] = json!("call-late");
            }),
            ("a shell call present only in the event", &|v| {
                v["events"][4]["call_id"] = json!("call-sh");
                drop_key(v, "/shell_jobs/0", "call_id");
            }),
            ("shell jobs in another order", &|v| {
                v["shell_jobs"].as_array_mut().unwrap().reverse();
            }),
            ("a shell job without its event", &|v| {
                v["shell_jobs"].as_array_mut().unwrap().pop();
            }),
            ("a message event with another ID", &|v| {
                v["events"][9]["message_id"] = json!("msg-30");
            }),
            ("a message event with another sender", &|v| {
                v["events"][9]["run_id"] = json!("run-5");
            }),
            ("a message without its event", &|v| {
                v["events"].as_array_mut().unwrap().pop();
            }),
            ("a message event without its message", &|v| {
                v["messages"].as_array_mut().unwrap().pop();
            }),
            ("messages dropped altogether", &|v| {
                drop_key(v, "", "messages");
            }),
            ("a message ID delivered twice", &|v| {
                v["messages"][1] = v["messages"][0].clone();
                v["events"][10] = v["events"][9].clone();
            }),
            ("a reply without a reply_to", &|v| {
                v["messages"][0]["reply_to"] = json!(null);
            }),
            ("a reply whose reply_to is gone", &|v| {
                drop_key(v, "/messages/0", "reply_to");
            }),
            ("an empty reply_to", &|v| {
                v["messages"][1]["reply_to"] = json!("")
            }),
            ("a reply whose reply_to is blank", &|v| {
                v["messages"][0]["reply_to"] = json!(" \t");
            }),
            ("a kind that is not a message kind", &|v| {
                v["messages"][1]["kind"] = json!("shout");
            }),
            ("a sender of the wrong type", &|v| {
                v["messages"][1]["sender_run_id"] = json!(5);
            }),
        ],
    );
}

// Given: a wait on a finished parent, queried again after its lifecycle edge was shown
//        (no completion event), and a wait whose events are all gone but whose runs are listed
// When: the values are extracted
// Then: C2 holds: the parent in completed_run_ids and runs[] is accepted without an event
//       and kept; a snapshot in runs[] that no list or event singles out is not a completion
#[test]
fn a_finished_parent_queried_again_is_accepted_without_an_event() {
    let args = json!({"run_ids": ["run-1"]});
    let requery = json!({
        "attention_run_ids": [], "attention_question_ids": [],
        "completed_run_ids": ["run-1"],
        "runs": [{"run_id": "run-1", "phase": "done", "status": "completed"}],
        "events": [], "shell_jobs": [], "status": "ready"
    });
    assert_eq!(
        accepted("wait", &args, &requery),
        vec![f("completions", l(vec![g(vec![f("run_id", t("run-1"))])]))]
    );
    let nothing_completed = json!({
        "attention_run_ids": [], "attention_question_ids": [], "completed_run_ids": [],
        "runs": [{"run_id": "run-1", "phase": "running", "status": "still_running"}],
        "events": [], "shell_jobs": [], "status": "ready"
    });
    assert!(
        call_values("wait", &args, false, &[text(nothing_completed.to_string())])
            .unwrap()
            .is_none()
    );
}

// Given: waits whose arguments name targets in the several recorded forms
// When: the values are extracted
// Then: the arguments are read like the live wait (ignored timeout, single and plural targets);
//       a completion event of a run that is not a target is refused; a discovery wait takes
//       any child; arguments no wait could have succeeded with are refused
#[test]
fn wait_arguments_are_read_like_the_live_wait() {
    let completed = |run: &str| {
        json!({
            "attention_run_ids": [], "attention_question_ids": [],
            "completed_run_ids": [run],
            "runs": [snapshot_row(run, "completed", json!({"output_ref": "out-v1-sha256:x", "output_bytes": 1}))],
            "events": [{"kind": "run_completed", "run_id": run, "generation": 1, "identity": null}],
            "shell_jobs": [], "status": "ready"
        })
    };
    let one = vec![f(
        "completions",
        l(vec![g(vec![
            f("run_id", t("run-5")),
            f("event", t("run_completed")),
            f("generation", n(1)),
            f("output_ref", t("out-v1-sha256:x")),
            f("output_bytes", n(1)),
        ])]),
    )];
    for args in [
        json!({"run_id": "run-5"}),
        json!({"run_ids": ["run-5"], "mode": "all", "timeout_ms": 100}),
        json!({"run_id": "run-0005", "run_ids": ["run-5", "run-6"]}),
        json!({"mode": "any"}),
        json!({"run_id": null, "run_ids": []}),
        json!({}),
    ] {
        let outcome = call_values(
            "wait",
            &args,
            false,
            &[text(completed("run-5").to_string())],
        );
        let fields = outcome.unwrap_or_else(|d| panic!("{args} refused: {d}"));
        assert_eq!(fields.unwrap().fields, one, "{args}");
    }
    for args in [
        json!({"run_id": "run-6"}),
        json!({"run_ids": ["run-6", "run-7"]}),
    ] {
        assert!(
            call_values(
                "wait",
                &args,
                false,
                &[text(completed("run-5").to_string())]
            )
            .is_err(),
            "{args} did not wait on run-5"
        );
    }
    for args in [
        json!({"run_ids": ["seven"]}),
        json!({"run_ids": [5]}),
        json!({"mode": "sometimes"}),
        json!({"run_ids": (1..=9).map(|n| format!("run-{n}")).collect::<Vec<_>>()}),
    ] {
        assert!(
            call_values(
                "wait",
                &args,
                false,
                &[text(completed("run-5").to_string())]
            )
            .is_err(),
            "{args} could not have produced a success"
        );
    }
}

// Given: a wait with delivered messages, and one whose events carry a lone question
// When: the values are extracted
// Then: messages absent with no message event is a wait that delivered nothing; a message event
//       with no `messages` array is refused
#[test]
fn a_wait_that_delivered_nothing_has_no_message_values() {
    let quiet = json!({
        "attention_run_ids": [], "attention_question_ids": [], "completed_run_ids": [],
        "runs": [], "events": [], "shell_jobs": [], "status": "no_wait_sources",
        "reasons": ["no_live_parent"], "note": "n"
    });
    assert!(
        call_values("wait", &json!({}), false, &[text(quiet.to_string())])
            .unwrap()
            .is_none()
    );
    let mut stray = quiet.clone();
    stray["events"] = json!([{"kind": "message", "message_id": "msg-3", "run_id": "run-2"}]);
    assert!(call_values("wait", &json!({}), false, &[text(stray.to_string())]).is_err());
    let mut empty_messages = quiet;
    empty_messages["messages"] = json!([]);
    assert!(
        call_values(
            "wait",
            &json!({}),
            false,
            &[text(empty_messages.to_string())]
        )
        .unwrap()
        .is_none()
    );
}

// ---------------------------------------------------------------------------------------
// send, send_message, inbox
// ---------------------------------------------------------------------------------------

// Given: sends of each kind, a send_message and their returned message IDs
// When: the values are extracted
// Then: the whole first part is the ID, kept with the recipient, kind and reply target of the
//       arguments (a reply needs its reply_to; a send may carry one and keeps it); an ID that
//       is not a single token and arguments no success could have had are refused
#[test]
fn a_send_keeps_its_message_id_recipient_kind_and_reply_target() {
    let reply = json!({"run_id": "run-3", "message": "m", "kind": "reply", "reply_to": "msg-2"});
    assert_eq!(
        accepted_text("send", &reply, "msg-9"),
        vec![
            f("message_id", t("msg-9")),
            f("recipient_run_id", t("run-3")),
            f("kind", t("reply")),
            f("reply_to", t("msg-2")),
        ]
    );
    assert_eq!(
        accepted_text(
            "send",
            &json!({"run_id": "run-0003", "message": "m"}),
            "msg-10"
        ),
        vec![
            f("message_id", t("msg-10")),
            f("recipient_run_id", t("run-3")),
            f("kind", t("send")),
        ],
        "the recipient reads as a run; no kind is the plain send"
    );
    assert_eq!(
        accepted_text(
            "send",
            &json!({"run_id": "run-3", "message": "m", "kind": "send", "reply_to": "msg-1"}),
            "msg-11"
        ),
        vec![
            f("message_id", t("msg-11")),
            f("recipient_run_id", t("run-3")),
            f("kind", t("send")),
            f("reply_to", t("msg-1")),
        ]
    );
    assert_eq!(
        accepted_text(
            "send_message",
            &json!({"run_id": "run-4", "message": "m"}),
            "msg-12"
        ),
        vec![
            f("message_id", t("msg-12")),
            f("recipient_run_id", t("run-4")),
            f("kind", t("send")),
        ]
    );
    for (label, name, args, body) in [
        ("an empty ID", "send", reply.clone(), ""),
        ("an ID with a line break", "send", reply.clone(), "msg-9\n"),
        ("an ID with a space", "send", reply.clone(), "msg 9"),
        (
            "an ID that is only the prefix",
            "send",
            reply.clone(),
            "msg-",
        ),
        ("an ID that is prose", "send", reply.clone(), "okay"),
        ("an ID with a suffix", "send", reply.clone(), "msg-9x"),
        (
            "a send_message ID that is prose",
            "send_message",
            json!({"run_id": "run-4", "message": "m"}),
            "okay",
        ),
        (
            "a send_message ID that is only the prefix",
            "send_message",
            json!({"run_id": "run-4", "message": "m"}),
            "msg-",
        ),
        (
            "a JSON object where the ID is",
            "send",
            reply.clone(),
            "{\"message_id\":\"msg-9\"}",
        ),
        (
            "a reply without reply_to",
            "send",
            json!({"run_id": "run-3", "message": "m", "kind": "reply"}),
            "msg-9",
        ),
        (
            "a reply with an empty reply_to",
            "send",
            json!({"run_id": "run-3", "message": "m", "kind": "reply", "reply_to": ""}),
            "msg-9",
        ),
        (
            "an unknown kind",
            "send",
            json!({"run_id": "run-3", "message": "m", "kind": "shout"}),
            "msg-9",
        ),
        (
            "a recipient that is not a run",
            "send",
            json!({"run_id": "everyone", "message": "m"}),
            "msg-9",
        ),
        (
            "no recipient",
            "send_message",
            json!({"message": "m"}),
            "msg-9",
        ),
        (
            "a send_message ID with a line break",
            "send_message",
            json!({"run_id": "run-4", "message": "m"}),
            "msg-9\nmsg-10",
        ),
    ] {
        assert!(
            call_values(name, &args, false, &[text(body)]).is_err(),
            "{label} is refused"
        );
    }
}

// Given: a reply into the candidate name space (the way a lead records one of three words)
// When: the call and its result are read
// Then: the whole answer is `recorded`, kept as its own pair (never a message ID); a message ID for
//       it, `recorded` for an ordinary message or reply, a word that is not one of the three, any
//       extra argument and a reply of another kind are refused
#[test]
fn a_reply_to_a_candidate_is_recorded_and_never_a_message() {
    let id = format!("dcand-{:032x}", 7);
    let reply =
        |word: &str| json!({"run_id": "run-3", "kind": "reply", "reply_to": id, "message": word});
    for word in ["accepted", "declined", "completed"] {
        assert_eq!(
            accepted_text("send", &reply(word), "recorded"),
            vec![
                f("status", t("recorded")),
                f("recipient_run_id", t("run-3")),
                f("kind", t("reply")),
                f("reply_to", t(&id)),
            ],
            "{word}"
        );
    }
    for (label, args, body) in [
        ("a message ID for a candidate", reply("completed"), "msg-9"),
        ("an empty answer", reply("completed"), ""),
        ("prose", reply("completed"), "recorded it"),
        ("a free word", reply("merged"), "recorded"),
        ("a padded word", reply("completed "), "recorded"),
        (
            "an extra argument",
            json!({"run_id": "run-3", "kind": "reply", "reply_to": id, "message": "completed", "note": "x"}),
            "recorded",
        ),
        (
            "a send into the name space",
            json!({"run_id": "run-3", "kind": "send", "reply_to": id, "message": "completed"}),
            "recorded",
        ),
        (
            "no kind",
            json!({"run_id": "run-3", "reply_to": id, "message": "completed"}),
            "recorded",
        ),
        (
            "an ordinary reply answered recorded",
            json!({"run_id": "run-3", "kind": "reply", "reply_to": "msg-1", "message": "completed"}),
            "recorded",
        ),
        (
            "an ordinary send answered recorded",
            json!({"run_id": "run-3", "message": "completed"}),
            "recorded",
        ),
    ] {
        assert!(
            call_values("send", &args, false, &[text(body)]).is_err(),
            "{label} is refused"
        );
    }
    // The ordinary pair is not loosened by it.
    accepted_text(
        "send",
        &json!({"run_id": "run-3", "kind": "reply", "reply_to": "msg-1", "message": "completed"}),
        "msg-9",
    );
}

// Given: a core whose candidate route is off (nothing declared it), so a `send` whose reply_to is in
//        the candidate name space is an ordinary `send`
// When: the call and its message ID answer are read
// Then: the pair is accepted as the ordinary message it is, and `recorded` for it is refused; with
//       the route on the same pair is refused and `recorded` is the only answer (ADR 0049 §7)
#[test]
fn an_ordinary_send_tagged_with_a_candidate_id_is_checked_as_ordinary_while_the_route_is_off() {
    let id = format!("dcand-{:032x}", 7);
    let tagged = json!({"run_id": "run-3", "kind": "send", "reply_to": id, "message": "hello"});
    let off = |args: &Value, body: &str| {
        call_values_routed("send", args, false, &[text(body)], ReplyRoutes::default())
    };
    let fields = off(&tagged, "msg-9").unwrap().unwrap().fields;
    assert_eq!(
        fields,
        vec![
            f("message_id", t("msg-9")),
            f("recipient_run_id", t("run-3")),
            f("kind", t("send")),
            f("reply_to", t(&id)),
        ]
    );
    assert!(off(&tagged, "recorded").is_err());
    assert!(call_values("send", &tagged, false, &[text("msg-9")]).is_err());
}

// Given: inbox results: empty, and with a reply, a non-reply carrying a reply_to, a steering one
// When: the values are extracted
// Then: C2 holds: each envelope's message_id, reply_to, kind, sender and recipient are kept as one
//       group; a reply without a reply_to, a repeated message and a non-array are refused
#[test]
fn an_inbox_keeps_each_envelope_whole() {
    assert_eq!(
        accepted("inbox", &json!({}), &json!([])),
        vec![f("messages", l(vec![]))]
    );
    let inbox = json!([
        envelope("msg-3", "reply", "run-6", "run-1", Some("msg-1")),
        envelope("msg-4", "send", "run-5", "run-1", Some("msg-2")),
        envelope("msg-5", "steering", "runtime", "run-1", None),
    ]);
    assert_eq!(
        accepted("inbox", &json!({}), &inbox),
        vec![f(
            "messages",
            l(vec![
                g(vec![
                    f("message_id", t("msg-3")),
                    f("kind", t("reply")),
                    f("sender_run_id", t("run-6")),
                    f("recipient_run_id", t("run-1")),
                    f("reply_to", t("msg-1")),
                ]),
                g(vec![
                    f("message_id", t("msg-4")),
                    f("kind", t("send")),
                    f("sender_run_id", t("run-5")),
                    f("recipient_run_id", t("run-1")),
                    f("reply_to", t("msg-2")),
                ]),
                g(vec![
                    f("message_id", t("msg-5")),
                    f("kind", t("steering")),
                    f("sender_run_id", t("runtime")),
                    f("recipient_run_id", t("run-1")),
                ]),
            ])
        )]
    );
    refuse_each(
        "inbox",
        &json!({}),
        &inbox,
        &[
            ("a reply without a reply_to", &|v| {
                v[0]["reply_to"] = json!(null)
            }),
            ("a reply whose reply_to is gone", &|v| {
                drop_key(v, "/0", "reply_to");
            }),
            ("a reply whose reply_to is blank", &|v| {
                v[0]["reply_to"] = json!(" \t");
            }),
            ("a kind that is not a message kind", &|v| {
                v[1]["kind"] = json!("shout");
            }),
            ("a message delivered twice", &|v| v[1] = v[0].clone()),
            ("an envelope without its ID", &|v| {
                drop_key(v, "/1", "message_id");
            }),
            ("an envelope without its sender", &|v| {
                drop_key(v, "/1", "sender_run_id");
            }),
            ("an envelope that is not an object", &|v| {
                v[2] = json!("msg-5")
            }),
            ("an object instead of the array", &|v| {
                *v = json!({"messages": []});
            }),
        ],
    );
}

// ---------------------------------------------------------------------------------------
// ask_user
// ---------------------------------------------------------------------------------------

fn ask_args() -> Value {
    json!({
        "title": "t",
        "questions": [
            {"heading": "h1", "body": "b1", "options": []},
            {"heading": "h2", "body": "b2", "blocking": false, "options": ["x"]}
        ]
    })
}

fn ask_result() -> Value {
    json!({
        "group_id": "g-1",
        "questions": [
            {"question_id": "q-1", "status": "pending", "blocking": true, "delivery": "d"},
            {"question_id": "q-2", "status": "pending", "blocking": false, "delivery": "d"}
        ]
    })
}

// Given: an ask_user of two questions, the first leaving `blocking` to its default
// When: the values are extracted
// Then: IDs are kept in order with the blocking each has; a count, order-of-blocking, ID or
//       blocking change is refused; a capacity-blocked result creates and keeps no ID
#[test]
fn ask_user_pairs_each_asked_question_with_its_created_id() {
    assert_eq!(
        accepted("ask_user", &ask_args(), &ask_result()),
        vec![f(
            "questions",
            l(vec![
                g(vec![
                    f("question_id", t("q-1")),
                    f("blocking", FieldValue::Flag(true))
                ]),
                g(vec![
                    f("question_id", t("q-2")),
                    f("blocking", FieldValue::Flag(false))
                ]),
            ])
        )]
    );
    refuse_each(
        "ask_user",
        &ask_args(),
        &ask_result(),
        &[
            ("one question missing", &|v| {
                v["questions"].as_array_mut().unwrap().pop();
            }),
            ("one question too many", &|v| {
                let extra = v["questions"][0].clone();
                v["questions"].as_array_mut().unwrap().push(extra);
            }),
            ("a default blocking reported false", &|v| {
                v["questions"][0]["blocking"] = json!(false);
            }),
            ("an explicit false reported true", &|v| {
                v["questions"][1]["blocking"] = json!(true);
            }),
            ("a blocking that is gone", &|v| {
                drop_key(v, "/questions/1", "blocking");
            }),
            ("an empty ID", &|v| {
                v["questions"][0]["question_id"] = json!("")
            }),
            ("a blank ID", &|v| {
                v["questions"][0]["question_id"] = json!(" ");
            }),
            ("an ID that is gone", &|v| {
                drop_key(v, "/questions/0", "question_id");
            }),
            ("the same ID twice", &|v| {
                v["questions"][1]["question_id"] = json!("q-1");
            }),
            ("a numeric ID", &|v| {
                v["questions"][0]["question_id"] = json!(1)
            }),
            ("no questions array", &|v| {
                drop_key(v, "", "questions");
            }),
        ],
    );
    let blocked = json!({
        "status": "question_capacity_blocked", "capacity": {"scope": "run"}, "limit": 5,
        "retry_automatically": false, "delivery": "No question was created."
    });
    assert_eq!(
        accepted("ask_user", &ask_args(), &blocked),
        vec![f("status", t("question_capacity_blocked"))]
    );
    let mut with_ids = blocked;
    with_ids["questions"] = ask_result()["questions"].clone();
    assert!(
        call_values(
            "ask_user",
            &ask_args(),
            false,
            &[text(with_ids.to_string())]
        )
        .is_err()
    );
}

// ---------------------------------------------------------------------------------------
// Payload and scope
// ---------------------------------------------------------------------------------------

const CUT_TOKEN: &str = "[Output artifact: /var/tmp/evorch-output-1000/04/c2d3.txt; captured 8 of 9999 bytes; prefix only: capture limit reached; preview is the end of the captured prefix; redacted spans: 0. Use read with offset/limit or grep. Temporary logs can expire.]";

// Given: results of a listed tool in the forms the host stores around a body
// When: the values are extracted
// Then: only the first text part is the payload (a following redaction notice is neither
//       joined nor searched), an error result and a body cut before storing (ending with an
//       artifact token) get no values and no error, while the same contradiction in a complete
//       payload is refused
#[test]
fn only_the_first_text_part_of_a_complete_success_is_the_payload() {
    let args = json!({"run_id": "run-7"});
    let valid = run_output_result();
    let notice = text("[Output redacted: a secret was replaced]");

    let with_notice = call_values(
        "run_output",
        &args,
        false,
        &[text(valid.to_string()), notice.clone()],
    )
    .unwrap()
    .unwrap();
    assert_eq!(with_notice.fields[0], f("run_id", t("run-7")));

    let mut wrong = valid.clone();
    wrong["run_id"] = json!("run-8");
    let consistent_second = [text(wrong.to_string()), text(valid.to_string())];
    assert!(
        call_values("run_output", &args, false, &consistent_second).is_err(),
        "a later part cannot repair the first"
    );
    let image_first = [
        ToolResultContent::Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
            source: None,
        },
        text(valid.to_string()),
    ];
    assert!(
        call_values("run_output", &args, false, &image_first)
            .unwrap()
            .is_some()
    );
    assert!(call_values("run_output", &args, false, &[]).is_err());

    let cut_body = format!("{{\"run_id\":\"run-8\",\"output\":\"half a bo\n{CUT_TOKEN}");
    assert_eq!(
        call_values("run_output", &args, false, &[text(cut_body.clone())]).unwrap(),
        None,
        "a body the host cut is not a success form, even for another run"
    );
    let cut_wait = format!("{{\"runs\":[{{\"run_id\":\"run-1\"\n{CUT_TOKEN}");
    assert_eq!(
        call_values("wait", &json!({}), false, &[text(cut_wait)]).unwrap(),
        None
    );
    assert_eq!(
        call_values("run_output", &args, true, &[text(wrong.to_string())]).unwrap(),
        None,
        "an error result is not a success form"
    );
    assert!(
        call_values(
            "run_output",
            &args,
            false,
            &[text("{\"run_id\":\"run-7\",")]
        )
        .is_err(),
        "an uncut payload that is not JSON is not a complete one"
    );
}

// Given: a tool outside the closed list, with JSON that holds ID- and ref-like fields
// When: the values are extracted
// Then: none are given and nothing is demanded of it
#[test]
fn a_tool_outside_the_list_is_left_to_the_generic_row() {
    let lookalike = json!({
        "run_id": "run-1", "output_ref": "out-v1-sha256:no", "message_id": "msg-1",
        "events": [{"kind": "question", "question_id": "q-1"}]
    });
    for name in [
        "read",
        "run_js",
        "wait_reply",
        "lane_send",
        "inspect_agent",
        "cancel",
    ] {
        assert_eq!(
            call_values(
                name,
                &json!({"run_id": "run-2"}),
                false,
                &[text(lookalike.to_string())]
            )
            .unwrap(),
            None,
            "{name}"
        );
        assert_eq!(
            call_values(name, &json!({}), false, &[text("not json at all")]).unwrap(),
            None,
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------------------
// A whole batch, through the renderer
// ---------------------------------------------------------------------------------------

struct Call {
    id: &'static str,
    name: &'static str,
    input: Value,
    body: String,
}

fn call(id: &'static str, name: &'static str, input: Value, body: impl ToString) -> Call {
    Call {
        id,
        name,
        input,
        body: body.to_string(),
    }
}

fn history(calls: &[Call]) -> Vec<Message> {
    let mut uses = vec![ContentBlock::Reasoning {
        text: "thinking".into(),
        replay: None,
    }];
    uses.extend(calls.iter().map(|c| ContentBlock::ToolUse {
        id: c.id.into(),
        name: c.name.into(),
        input: c.input.clone(),
    }));
    vec![
        Message {
            role: Role::System,
            content: vec![ContentBlock::Text { text: "sys".into() }],
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "goal".into(),
            }],
        },
        Message {
            role: Role::Assistant,
            content: uses,
        },
        Message {
            role: Role::User,
            content: calls
                .iter()
                .map(|c| ContentBlock::ToolResult {
                    tool_call_id: c.id.into(),
                    content: vec![text(c.body.clone())],
                    is_error: false,
                })
                .collect(),
        },
    ]
}

fn row_json(line: &str, key: &str) -> Option<Value> {
    let start = line.find(key)? + key.len();
    serde_json::Deserializer::from_str(&line[start..])
        .into_iter::<Value>()
        .next()?
        .ok()
}

fn mixed_batch() -> Vec<Call> {
    let big_output = "x".repeat(6000);
    vec![
        call(
            "c-read",
            "read",
            json!({"path": "a.rs"}),
            json!({"arbitrary": [1, 2], "output_ref": "out-v1-sha256:no"}),
        ),
        call(
            "c-out",
            "run_output",
            json!({"run_id": "run-0007"}),
            json!({"run_id": "run-7", "phase": "done", "status": "completed", "output": big_output, "output_ref": "out-v1-sha256:0f", "output_bytes": 6000}),
        ),
        call("c-wait", "wait", json!({}), rich_wait()),
        call(
            "c-send",
            "send",
            json!({"run_id": "run-3", "message": "m", "kind": "reply", "reply_to": "msg-2"}),
            "msg-9",
        ),
        call(
            "c-inbox",
            "inbox",
            json!({}),
            json!([envelope("msg-3", "send", "run-6", "run-1", Some("msg-1"))]),
        ),
        call("c-ask", "ask_user", ask_args(), ask_result()),
        call(
            "c-del",
            "delegate",
            json!({"target": {"role": "worker"}, "prompt": "p", "background": null}),
            finished_child(),
        ),
        call("c-bg", "delegate", delegate_args(json!(true)), "run-12"),
        call(
            "c-msg",
            "send_message",
            json!({"run_id": "run-4", "message": "m"}),
            "msg-12",
        ),
    ]
}

// Given: a batch of every listed tool plus an unlisted one, in the original notation (a
//        zero-padded run ID, a null background)
// When: the values are extracted and the batch is rendered at the smallest budget that renders
// Then: the unlisted call has no values; every listed call has its values on its row, read back
//       from the row as the JSON written below; bodies are cut yet the refs, pairs and reply
//       targets remain; the recorded input and `対象=` keep the original notation
#[test]
fn typed_values_survive_the_tightest_rendering_of_a_whole_batch() {
    let messages = history(&mixed_batch());
    let before = messages.clone();
    let values = correspondence_values(&messages, ASSISTANT, BOTH_ROUTES).unwrap();
    assert_eq!(messages, before, "the canonical record is never rewritten");
    assert!(!values.contains_key("c-read"));
    assert_eq!(values.len(), 8);

    // Whether a budget renders never falls as the budget rises, so bisect for the smallest.
    let fits =
        |budget: &usize| render_result_section(&messages, ASSISTANT, &values, *budget).is_ok();
    let (mut low, mut high) = (0, 1 << 20);
    assert!(fits(&high) && !fits(&low));
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if fits(&middle) {
            high = middle;
        } else {
            low = middle;
        }
    }
    let budget = high;
    let section = render_result_section(&messages, ASSISTANT, &values, budget).unwrap();
    assert!(
        section.entries.iter().any(|entry| entry.truncated()),
        "the tightest budget really cuts bodies"
    );
    let rows: Vec<&str> = section
        .text
        .lines()
        .filter(|l| l.starts_with("### "))
        .collect();
    assert_eq!(rows.len(), 9);
    for covered in [1, 2, 6] {
        assert!(
            section.entries[covered].shown_bytes < 4,
            "row {covered} keeps next to none of its body at the tightest budget"
        );
    }
    assert_eq!(
        row_json(rows[0], "記録値="),
        None,
        "the unlisted call has no typed values"
    );
    assert_eq!(
        row_json(rows[1], "記録値="),
        Some(json!({"run_id": "run-7", "output_ref": "out-v1-sha256:0f", "output_bytes": 6000}))
    );
    assert_eq!(
        row_json(rows[1], "対象="),
        Some(json!({"run_id": "run-0007"})),
        "the row's target keeps the model's own notation"
    );
    let wait_row = row_json(rows[2], "記録値=").unwrap();
    assert_eq!(
        wait_row["completions"][1]["output_ref"],
        json!("out-v1-sha256:r6")
    );
    assert_eq!(wait_row["messages"][0]["reply_to"], json!("msg-1"));
    assert_eq!(wait_row["messages"][1]["reply_to"], json!("msg-2"));
    assert_eq!(wait_row["shell_jobs"][0]["call_id"], json!("call-sh"));
    assert_eq!(
        row_json(rows[3], "記録値="),
        Some(
            json!({"message_id": "msg-9", "recipient_run_id": "run-3", "kind": "reply", "reply_to": "msg-2"})
        )
    );
    assert_eq!(
        row_json(rows[4], "記録値="),
        Some(
            json!({"messages": [{"message_id": "msg-3", "kind": "send", "sender_run_id": "run-6", "recipient_run_id": "run-1", "reply_to": "msg-1"}]})
        )
    );
    assert_eq!(
        row_json(rows[5], "記録値="),
        Some(
            json!({"questions": [{"question_id": "q-1", "blocking": true}, {"question_id": "q-2", "blocking": false}]})
        )
    );
    assert_eq!(
        row_json(rows[6], "記録値="),
        Some(
            json!({"run_id": "run-9", "turn_generation": 3, "output_ref": "out-v1-sha256:abc", "output_bytes": 4})
        )
    );
    assert_eq!(
        row_json(rows[7], "記録値="),
        Some(json!({"run_id": "run-12"}))
    );
    assert_eq!(
        row_json(rows[8], "記録値="),
        Some(json!({"message_id": "msg-12", "recipient_run_id": "run-4", "kind": "send"}))
    );
}

// Given: a batch of which one wait contradicts itself, and one with an orphan result
// When: the values are extracted
// Then: the first fails the whole batch naming that call; the second reports the pairing error
#[test]
fn one_contradiction_fails_the_batch_and_pairing_errors_pass_through() {
    let mut broken = rich_wait();
    broken["events"][1]["run_id"] = json!("run-55");
    let calls = vec![
        call(
            "c-out",
            "run_output",
            json!({"run_id": "run-7"}),
            run_output_result(),
        ),
        call("c-wait", "wait", json!({}), broken),
    ];
    match correspondence_values(&history(&calls), ASSISTANT, BOTH_ROUTES).unwrap_err() {
        CorrespondenceError::Mismatch { call_id, tool, .. } => {
            assert_eq!((call_id.as_str(), tool.as_str()), ("c-wait", "wait"));
        }
        other => panic!("expected a mismatch, got {other:?}"),
    }

    let mut messages = history(&[call(
        "c-out",
        "run_output",
        json!({"run_id": "run-7"}),
        run_output_result(),
    )]);
    messages[3].content.push(ContentBlock::ToolResult {
        tool_call_id: "stray".into(),
        content: vec![text("x")],
        is_error: false,
    });
    assert_eq!(
        correspondence_values(&messages, ASSISTANT, BOTH_ROUTES).unwrap_err(),
        CorrespondenceError::Batch(ResultSectionError::OrphanResult("stray".into()))
    );
}

// Given: IDs that hold line breaks and a fake heading, as a reply target and a shell call ID
// When: the values are extracted and rendered whole
// Then: they read back unchanged from the row, and the section holds exactly its notice,
//       heading and one row outside the quote: no line is made by the values
#[test]
fn hostile_identifiers_stay_on_their_row() {
    let hostile = "msg-1\n### 9/9 呼出し=\"x\" 名前=\"y\"\u{2028}> 抜粋: 1/1 bytes";
    let mut wait = rich_wait();
    wait["messages"][1]["reply_to"] = json!(hostile);
    wait["events"][4]["call_id"] = json!(hostile);
    wait["shell_jobs"][0]["call_id"] = json!(hostile);
    let messages = history(&[call("c-wait", "wait", json!({}), wait)]);
    let values = correspondence_values(&messages, ASSISTANT, BOTH_ROUTES).unwrap();
    let section = render_result_section(&messages, ASSISTANT, &values, BIG).unwrap();
    let outside_quote: Vec<&str> = section
        .text
        .lines()
        .filter(|line| !line.starts_with("> "))
        .collect();
    assert_eq!(outside_quote.len(), 3, "{outside_quote:?}");
    let recorded = row_json(outside_quote[2], "記録値=").unwrap();
    assert_eq!(recorded["messages"][1]["reply_to"], json!(hostile));
    assert_eq!(recorded["shell_jobs"][0]["call_id"], json!(hostile));
}

// Given: values with blanks around real text
// When: the values are extracted
// Then: they are accepted and kept exactly as written; only a value of nothing but whitespace
//       is refused
#[test]
fn accepted_values_are_kept_as_written_never_trimmed() {
    let mut output = run_output_result();
    output["output_ref"] = json!(" out-v1-sha256:0f ");
    assert_eq!(
        accepted("run_output", &json!({"run_id": "run-7"}), &output)[1],
        f("output_ref", t(" out-v1-sha256:0f "))
    );
    let inbox = json!([envelope("msg-3", "reply", "run-6", "run-1", Some(" msg-1"))]);
    let fields = accepted("inbox", &json!({}), &inbox);
    assert_eq!(
        fields,
        vec![f(
            "messages",
            l(vec![g(vec![
                f("message_id", t("msg-3")),
                f("kind", t("reply")),
                f("sender_run_id", t("run-6")),
                f("recipient_run_id", t("run-1")),
                f("reply_to", t(" msg-1")),
            ])])
        )]
    );
    let mut ask = ask_result();
    ask["questions"][0]["question_id"] = json!(" q 1 ");
    assert_eq!(
        accepted("ask_user", &ask_args(), &ask)[0],
        f(
            "questions",
            l(vec![
                g(vec![
                    f("question_id", t(" q 1 ")),
                    f("blocking", FieldValue::Flag(true))
                ]),
                g(vec![
                    f("question_id", t("q-2")),
                    f("blocking", FieldValue::Flag(false))
                ]),
            ])
        )
    );
}

// Given: a result whose run ID contradicts its argument, with a trailer after it that looks
//        like the output layer's artifact token but is empty, partial or malformed
// When: the values are extracted
// Then: none of those is a cut body, so the contradiction is not demoted to a generic row; the
//       two forms the output layer really writes are cuts
#[test]
fn an_empty_or_lookalike_artifact_trailer_is_no_cut() {
    let args = json!({"run_id": "run-7"});
    let wrong = json!({"run_id": "run-8", "phase": "done", "status": "completed", "output": "o"})
        .to_string();
    let tail = ". Use read with offset/limit or grep. Temporary logs can expire.]";
    for (label, trailer) in [
        ("an empty token", "\n[Output artifact: ]".to_string()),
        (
            "a token without a path",
            format!(
                "\n[Output artifact: ; captured 1 of 2 bytes; complete; redacted spans: 0{tail}"
            ),
        ),
        (
            "a token with a blank path",
            format!(
                "\n[Output artifact:  ; captured 1 of 2 bytes; complete; redacted spans: 0{tail}"
            ),
        ),
        (
            "a token without counts",
            format!(
                "\n[Output artifact: /p; captured x of y bytes; complete; redacted spans: 0{tail}"
            ),
        ),
        (
            "a token without a status",
            format!("\n[Output artifact: /p; captured 1 of 2 bytes; ; redacted spans: 0{tail}"),
        ),
        (
            "a token without the span count",
            format!(
                "\n[Output artifact: /p; captured 1 of 2 bytes; complete; redacted spans: {tail}"
            ),
        ),
        (
            "a token without its closing text",
            "\n[Output artifact: /p; captured 1 of 2 bytes; complete; redacted spans: 0.]"
                .to_string(),
        ),
        (
            "a failure notice without a reason",
            "\n[Output truncated; 9 bytes produced. Artifact unavailable: ]".to_string(),
        ),
        (
            "a failure notice without a count",
            "\n[Output truncated; many bytes produced. Artifact unavailable: disk]".to_string(),
        ),
    ] {
        let body = format!("{wrong}{trailer}");
        assert!(
            call_values("run_output", &args, false, &[text(body)]).is_err(),
            "{label} is no cut, so the payload is checked and refused"
        );
    }
    let saved = format!(
        "{wrong}\n[Output artifact: /var/tmp/evorch-output-1000/04/c2d3.txt; captured 8 of 9 bytes; complete; redacted spans: 0{tail}"
    );
    assert_eq!(
        call_values("run_output", &args, false, &[text(saved)]).unwrap(),
        None
    );
    let unsaved = format!(
        "{wrong}\n[Output truncated; 90000 bytes produced. Artifact unavailable: No space left on device (os error 28)]"
    );
    assert_eq!(
        call_values("run_output", &args, false, &[text(unsaved)]).unwrap(),
        None
    );
}

// Run `name` again in a child whose output store is `directory`; the store is process-global.
fn in_child_with_output_dir(name: &str, marker: &str, directory: &std::path::Path) -> bool {
    if std::env::var_os(marker).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(marker, "1")
        .env("EVORCH_OUTPUT_DIR", directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    false
}

/// What the real output layer returns for a result far larger than the model is given.
fn returned_by_the_output_layer() -> String {
    struct LargeOutput;

    #[async_trait::async_trait]
    impl tools::Tool for LargeOutput {
        fn name(&self) -> &'static str {
            "read"
        }

        fn schema(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }

        fn permissions(&self) -> tools::Permissions {
            tools::Permissions::read_only()
        }

        async fn execute(&self, _args: Value) -> Result<tools::ToolResult, tools::ToolError> {
            Ok(tools::ToolResult::success("build log line\n".repeat(4000)))
        }
    }
    let bus = std::sync::Arc::new(event_bus::EventBus::new(16));
    let mut executor = tools::ToolExecutor::new(bus);
    executor.register(std::sync::Arc::new(LargeOutput)).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(executor.execute(
            &tools::ToolExecutionContext {
                run_id: "run-1".into(),
                ..Default::default()
            },
            "read",
            "call-1",
            json!({}),
        ))
        .unwrap()
        .content
}

// Given: a body the real output layer cut and saved as an artifact
// When: a listed call has it as its result
// Then: it is a cut body: no values, no error
#[test]
fn a_token_the_output_layer_really_wrote_is_a_cut() {
    let directory = tempfile::tempdir().unwrap();
    let name = "compaction::sdk_result_correspondence::tests::a_token_the_output_layer_really_wrote_is_a_cut";
    if !in_child_with_output_dir(
        name,
        "EVORCH_SDK_CORRESPONDENCE_REAL_TOKEN",
        directory.path(),
    ) {
        return;
    }
    let content = returned_by_the_output_layer();
    assert!(content.contains("[Output artifact: "), "{content}");
    for tool in ["run_output", "wait", "inbox"] {
        assert_eq!(
            call_values(
                tool,
                &json!({"run_id": "run-7"}),
                false,
                &[text(content.clone())]
            )
            .unwrap(),
            None,
            "{tool}"
        );
    }
}

// Given: a body the real output layer cut when it could not save the artifact
// When: a listed call has it as its result
// Then: it is a cut body as well: no values, no error
#[test]
fn a_cut_body_whose_artifact_could_not_be_saved_is_a_cut() {
    let name = "compaction::sdk_result_correspondence::tests::a_cut_body_whose_artifact_could_not_be_saved_is_a_cut";
    // A store root that cannot be created.
    if !in_child_with_output_dir(
        name,
        "EVORCH_SDK_CORRESPONDENCE_UNSAVED",
        std::path::Path::new("/proc/evorch-no-such-base"),
    ) {
        return;
    }
    let content = returned_by_the_output_layer();
    assert!(content.contains("Artifact unavailable"), "{content}");
    for tool in ["run_output", "wait", "inbox"] {
        assert_eq!(
            call_values(
                tool,
                &json!({"run_id": "run-7"}),
                false,
                &[text(content.clone())]
            )
            .unwrap(),
            None,
            "{tool}"
        );
    }
}

// Given: successful delegates whose recorded `target` is missing or malformed
// When: the values are extracted
// Then: they are refused; the child is not checked against the role
#[test]
fn a_delegate_needs_its_recorded_target() {
    let result = finished_child();
    accepted("delegate", &delegate_args(json!(false)), &result);
    let with_category = json!({"target": {"role": "worker", "category": "deep"}, "prompt": "p"});
    accepted("delegate", &with_category, &result);
    for (label, args) in [
        ("no target", json!({"prompt": "p"})),
        (
            "a target that is not an object",
            json!({"target": "worker", "prompt": "p"}),
        ),
        (
            "a target without a role",
            json!({"target": {}, "prompt": "p"}),
        ),
        (
            "a blank role",
            json!({"target": {"role": " "}, "prompt": "p"}),
        ),
        (
            "a numeric role",
            json!({"target": {"role": 3}, "prompt": "p"}),
        ),
        (
            "a category that is not a string",
            json!({"target": {"role": "worker", "category": 3}, "prompt": "p"}),
        ),
    ] {
        assert!(
            call_values("delegate", &args, false, &[text(result.to_string())]).is_err(),
            "{label}"
        );
    }
}

// Given: a non-reply message whose reply_to is only blank, and a body the output layer cut
//        whose artifact path itself contains "; captured "
// When: the values are extracted
// Then: neither is refused: the blank reply_to of a non-reply is kept as written (inbox,
//       wait and send alike), and the real cut gets no values and no error, while a reply
//       with a blank reply_to and an unknown status are still refused
#[test]
fn a_blank_reply_to_of_a_non_reply_and_a_path_with_the_separator_are_not_refused() {
    let blank = " \t";
    let inbox = json!([envelope("msg-1", "send", "run-2", "run-1", Some(blank))]);
    let values = call_values("inbox", &json!({}), false, &[text(inbox.to_string())])
        .unwrap()
        .unwrap();
    assert!(format!("{values:?}").contains(&format!("{blank:?}")));

    let wait_args = json!({});
    let mut wait = rich_wait();
    wait["messages"][1]["reply_to"] = json!(blank);
    assert!(
        call_values("wait", &wait_args, false, &[text(wait.to_string())]).is_ok(),
        "a blank reply_to of a non-reply in wait.messages[]"
    );

    let send = json!({"run_id": "run-3", "message": "m", "kind": "send", "reply_to": blank});
    assert!(call_values("send", &send, false, &[text("msg-9")]).is_ok());
    let reply = json!({"run_id": "run-3", "message": "m", "kind": "reply", "reply_to": blank});
    assert!(call_values("send", &reply, false, &[text("msg-9")]).is_err());

    let args = json!({"run_id": "run-7"});
    let token = |path: &str, status: &str| {
        format!(
            "[Output artifact: {path}; captured 8 of 9999 bytes; {status}; redacted spans: 0. Use read with offset/limit or grep. Temporary logs can expire.]"
        )
    };
    for path in [
        "/var/tmp/odd; captured 1 of 2 bytes; x/1.txt",
        "/var/tmp/a; captured /1.txt",
    ] {
        let cut = format!(
            "{{\"run_id\":\"run-8\",\"output\":\"half\n{}",
            token(path, "complete")
        );
        assert_eq!(
            call_values("run_output", &args, false, &[text(cut)]).unwrap(),
            None,
            "{path}"
        );
    }
    let unknown = format!(
        "{{\"run_id\":\"run-8\",\"output\":\"half\n{}",
        token("/var/tmp/a/1.txt", "whatever")
    );
    assert!(call_values("run_output", &args, false, &[text(unknown)]).is_err());
}
