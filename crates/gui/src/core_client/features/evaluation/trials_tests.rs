//! The trials of a member drawn headless: the cards by configuration, the live conversation of a
//! running trial, what happens when it ends, the notice badge, and what is read again when.
use super::tests::{
    NARROW, WIDE, answer_first_list, detail, detail_of, gets, group_answer, group_id, is_list,
    list_answer, member_in, open_group, open_group_on, read_failed, report_answer, row_with,
    screen_of, view,
};
use super::*;
use crate::core_client::features::FeatureAction;
use crate::core_client::features::execution::tests::{
    Screen, answer, asked, come_back, query_of, tool_committed,
};
use crate::panes::evaluation_widgets::member_phase_label;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::{Value, json};
use workbench_protocol::{
    ids::OperationId,
    namespaces::{
        diagnostics::ReadOutcome,
        evaluation::{
            EvaluationMemberTrials, EvaluationNoticeThread, EvaluationTranscriptPage,
            EvaluationTrialCard, EvaluationTrialSummary, GetEvaluationTranscript,
            GetEvaluationTrial, ListEvaluationTrials,
        },
    },
    operation::OperationState,
};

fn card(label: &str, index: u32, state: &str, tokens: Option<u64>) -> EvaluationTrialCard {
    serde_json::from_value(json!({
        "trial": {"label": label, "index": index}, "state": state,
        "started_at": "10:14", "tokens": tokens,
    }))
    .unwrap()
}

fn finished(label: &str, index: u32, status: &str, tokens: u64) -> EvaluationTrialCard {
    serde_json::from_value(json!({
        "trial": {"label": label, "index": index}, "state": "finished",
        "tokens": tokens,
        "outcome": {"label": label, "index": index, "status": status, "reason": "",
            "user_turns": 4, "tokens": tokens, "tool_calls": 31, "elapsed_ms": 372_000,
            "denied_requests": 0, "pushed_refs": 0},
    }))
    .unwrap()
}

fn ready<T>(operation: &OperationId, data: T) -> Box<ReadOutcome<T>> {
    Box::new(ReadOutcome {
        operation: view(operation, OperationState::Ready),
        data: Some(data),
    })
}

fn trials_reply(
    operation: &OperationId,
    phase: EvaluationMemberPhase,
    cards: Vec<EvaluationTrialCard>,
) -> FeatureReply {
    trials_reply_of(operation, "m-a", phase, cards)
}

fn trials_reply_of(
    operation: &OperationId,
    member: &str,
    phase: EvaluationMemberPhase,
    cards: Vec<EvaluationTrialCard>,
) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Trials(ready(
        operation,
        EvaluationMemberTrials {
            member: member_in(member, 0, "thr-b", phase),
            trials: cards,
            trials_omitted: 0,
            trials_unlisted: 0,
        },
    )))))
}

fn entry(row: u64, kind: &str, text: &str) -> Value {
    json!({"row": row, "offset": 0, "kind": kind, "text": text})
}

fn page_reply(
    operation: &OperationId,
    entries: Vec<Value>,
    next: &str,
    more: bool,
) -> FeatureReply {
    let page: EvaluationTranscriptPage = serde_json::from_value(json!({
        "presence": "present", "entries": entries, "next": next, "more": more,
    }))
    .unwrap();
    FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Transcript(
        ready(operation, page),
    ))))
}

fn summary_reply(operation: &OperationId, reported: bool) -> FeatureReply {
    summary_reply_with(operation, reported, |_| ())
}

/// [`summary_reply`] with its JSON changed by `patch` first.
fn summary_reply_with(
    operation: &OperationId,
    reported: bool,
    patch: impl FnOnce(&mut Value),
) -> FeatureReply {
    let mut value = json!({
        "outcome": "present",
        "result": {
            "line": {"label": "baseline", "index": 1, "status": "completed", "reason": "the assistant finished",
                "user_turns": 4, "tokens": 182_000, "tool_calls": 31, "elapsed_ms": 372_000,
                "denied_requests": 1, "pushed_refs": 0, "verification_passed": true},
            "denied": [{"tool": "shell", "input": "curl https://x", "reason": "network"}],
            "denied_omitted": 0, "pushed": [], "pushed_omitted": 0,
            "verification": {"command": "cargo test -p gui restart", "passed": true, "timed_out": false,
                "elapsed_ms": 41_000, "stdout_tail": "12 passed", "stderr_tail": ""},
        },
        "diff": "present",
        "changed_files": [{"path": "crates/gui/src/restart.rs", "path_exact": true, "added": 18, "removed": 6, "binary": false}],
        "changed_files_omitted": 0, "changed_files_complete": true,
        "report": if reported { "present" } else { "missing" },
        "reported": if reported { json!({"cost_micro_usd": 840_000, "cost_complete": true,
            "checks": {"passed": 3, "failed": 0, "indeterminate": 0, "replay_valid": true},
            "external_dependencies": [], "external_omitted": 0}) } else { Value::Null },
    });
    patch(&mut value);
    let summary: EvaluationTrialSummary = serde_json::from_value(value).unwrap();
    FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Trial(ready(
        operation, summary,
    )))))
}

fn pick<T>(
    acts: &[FeatureAction],
    pick: impl Fn(&EvaluationQuery) -> Option<T>,
) -> Option<(u64, T)> {
    acts.iter().find_map(|act| match query_of(act) {
        Query::Evaluation(query) => pick(query).map(|found| (act.tag, found)),
        _ => None,
    })
}

fn pick_list(acts: &[FeatureAction]) -> Option<(u64, ListEvaluationTrials)> {
    pick(acts, |query| match query {
        EvaluationQuery::ListEvaluationTrials(list) => Some(list.clone()),
        _ => None,
    })
}

fn pick_transcript(acts: &[FeatureAction]) -> Option<(u64, GetEvaluationTranscript)> {
    pick(acts, |query| match query {
        EvaluationQuery::GetEvaluationTranscript(get) => Some(get.clone()),
        _ => None,
    })
}

fn pick_summary(acts: &[FeatureAction]) -> Option<(u64, GetEvaluationTrial)> {
    pick(acts, |query| match query {
        EvaluationQuery::GetEvaluationTrial(get) => Some(get.clone()),
        _ => None,
    })
}

fn pick_report(acts: &[FeatureAction]) -> Option<(u64, GetEvaluationReport)> {
    pick(acts, |query| match query {
        EvaluationQuery::GetEvaluationReport(get) => Some(get.clone()),
        _ => None,
    })
}

fn has_report_ask(acts: &[FeatureAction]) -> bool {
    pick(acts, |query| match query {
        EvaluationQuery::GetEvaluationReport(_) => Some(()),
        _ => None,
    })
    .is_some()
}

fn polling() -> EvaluationFeature {
    EvaluationFeature {
        poll: Duration::ZERO,
        ..EvaluationFeature::default()
    }
}

/// The member's page of `g-ok` on a screen one column wide, with its trials read.
fn member_screen(
    feature: EvaluationFeature,
    phase: EvaluationMemberPhase,
    cards: Vec<EvaluationTrialCard>,
) -> Harness<'static, Screen> {
    member_screen_on(feature, phase, cards, NARROW)
}

fn member_screen_on(
    feature: EvaluationFeature,
    phase: EvaluationMemberPhase,
    cards: Vec<EvaluationTrialCard>,
    size: egui::Vec2,
) -> Harness<'static, Screen> {
    let group_phase = if crate::panes::evaluation_widgets::member_is_active(phase) {
        EvaluationGroupPhase::Running
    } else {
        EvaluationGroupPhase::Finished
    };
    let mut screen = open_group_on(
        feature,
        detail(group_phase, vec![member_in("m-a", 0, "thr-b", phase)]),
        &[],
        size,
    );
    screen
        .get_by_label(&format!("thr-b: {}", member_phase_label(phase)))
        .click();
    let acts = asked(&mut screen);
    assert!(has_report_ask(&acts), "the report is read first");
    let (tag, list) = pick_list(&acts).expect("the trials are read");
    answer(
        &mut screen,
        tag,
        trials_reply(&list.operation_id, phase, cards),
    );
    open_trials_tab(&mut screen);
    screen
}

// Given: a member that runs, with baseline #1, baseline #2 (running) and candidate #1
// When: its page is drawn
// Then: the trials are cards in one column, a heading for each configuration in plan order and
//       its cards by number under it; a running card shows its tokens so far, a finished one its
//       numbers; the page reads itself again, so it has no Refresh
#[test]
fn the_trials_are_one_column_of_cards_under_a_heading_for_each_configuration() {
    let cards = vec![
        card("baseline", 2, "running", Some(4_200)),
        finished("candidate", 1, "completed", 182_000),
        finished("baseline", 1, "completed", 96_000),
    ];
    let screen = member_screen(
        EvaluationFeature::default(),
        EvaluationMemberPhase::RunningTrials,
        cards,
    );
    let baseline = screen.get_by_label("baseline").rect();
    let b1 = screen.get_by_label("baseline #1: Completed").rect();
    let b2 = screen.get_by_label("baseline #2: Running").rect();
    let candidate = screen.get_by_label("candidate").rect();
    let c1 = screen.get_by_label("candidate #1: Completed").rect();
    assert!(
        baseline.min.y < b1.min.y
            && b1.min.y < b2.min.y
            && b2.min.y < candidate.min.y
            && candidate.min.y < c1.min.y,
        "a heading above its cards, #1 above #2, baseline above candidate"
    );
    assert!(
        (b1.min.x - b2.min.x).abs() < 1.0 && (b1.min.x - c1.min.x).abs() < 1.0,
        "one column"
    );
    screen.get_by_label("4.2k tokens so far");
    screen.get_by_label("4 turns · 182k tokens · 31 tool calls · 6m 12s");
    screen.get_by_label("Live");
}

fn open_running_trial(
    screen: &mut Harness<'static, Screen>,
) -> (u64, GetEvaluationTranscript, Vec<FeatureAction>) {
    screen.get_by_label("baseline #1: Running").click();
    let acts = asked(screen);
    let (tag, first) = pick_transcript(&acts).expect("the conversation is read from its start");
    (tag, first, acts)
}

// Given: a trial that runs, open
// When: its first page says nothing more can be read yet, then an empty page, then a new line
// Then: each time the next read is made from the same cursor without a click, the line appears,
//       the Summary cannot be pressed, and nothing replies or approves
#[test]
fn a_running_trial_is_followed_from_the_same_cursor() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", Some(100))],
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    assert_eq!(first.trial.label, "baseline");
    assert!(first.after.is_none());
    assert!(
        screen
            .get_by_label("Summary")
            .accesskit_node()
            .is_disabled()
    );
    answer(
        &mut screen,
        tag,
        page_reply(
            &first.operation_id,
            vec![
                entry(1, "user", "Fix the flaky restart test"),
                entry(2, "assistant", "I will look at it"),
            ],
            "c1",
            false,
        ),
    );
    screen.get_by_label("Fix the flaky restart test");
    screen.get_by_label("Running…");
    screen.get_by_label("100 tokens so far");

    for _ in 0..2 {
        let acts = asked(&mut screen);
        let (tag, again) = pick_transcript(&acts).expect("read again");
        assert_eq!(again.after.as_ref().map(|c| c.as_str()), Some("c1"));
        answer(
            &mut screen,
            tag,
            page_reply(&again.operation_id, vec![], "c1", false),
        );
    }
    let acts = asked(&mut screen);
    let (tag, again) = pick_transcript(&acts).expect("read again");
    answer(
        &mut screen,
        tag,
        page_reply(
            &again.operation_id,
            vec![entry(3, "tool", "cargo test")],
            "c2",
            true,
        ),
    );
    screen.get_by_label_contains("cargo test");
    // More can be read right now: the next page is asked for at once, from the new cursor.
    let acts = asked(&mut screen);
    let (_, next) = pick_transcript(&acts).expect("the next page");
    assert_eq!(next.after.as_ref().map(|c| c.as_str()), Some("c2"));
    assert!(screen.query_by_label("Reply").is_none());
}

// Given: the same trial, but its conversation is not readable this time
// When: a page comes back missing
// Then: what was read stays, "Could not read…" says it is read again, and the next read is made
#[test]
fn a_conversation_that_cannot_be_read_now_keeps_the_lines_and_is_read_again() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", None)],
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    answer(
        &mut screen,
        tag,
        page_reply(
            &first.operation_id,
            vec![entry(1, "assistant", "first line")],
            "c1",
            false,
        ),
    );
    let acts = asked(&mut screen);
    let (tag, again) = pick_transcript(&acts).unwrap();
    let missing: EvaluationTranscriptPage = serde_json::from_value(json!({
        "presence": "missing", "entries": [], "next": "c1", "more": false,
    }))
    .unwrap();
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Transcript(
            ready(&again.operation_id, missing),
        )))),
    );
    screen.get_by_label("first line");
    screen.get_by_label("Could not read the transcript this time; it is read again.");
    let acts = asked(&mut screen);
    let (_, retry) = pick_transcript(&acts).expect("read again");
    assert_eq!(retry.after.as_ref().map(|c| c.as_str()), Some("c1"));
}

// Given: a running trial that is open
// When: the list says it finished, with the member
// Then: its summary, the rest of its conversation and the member's report are read, the screen
//       turns to the Summary once, and the Transcript can be chosen again
#[test]
fn a_trial_that_ends_turns_to_its_summary_once() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", Some(100))],
    );
    let (tag, first, opened) = open_running_trial(&mut screen);
    answer(
        &mut screen,
        tag,
        page_reply(
            &first.operation_id,
            vec![entry(1, "assistant", "all done")],
            "c1",
            false,
        ),
    );
    // The poll asks the list again; it now says the trial and the member finished.
    let (tag, list) = pick_list(&opened).expect("the list is read again");
    answer(
        &mut screen,
        tag,
        trials_reply(
            &list.operation_id,
            EvaluationMemberPhase::Finished,
            vec![finished("baseline", 1, "completed", 182_000)],
        ),
    );
    let acts = asked(&mut screen);
    let (summary_tag, summary) = pick_summary(&acts).expect("the summary is read");
    assert!(
        has_report_ask(&acts),
        "the report is read once the member stopped"
    );
    let (last_tag, last) = pick_transcript(&acts).expect("the rest of the conversation");
    assert_eq!(last.after.as_ref().map(|c| c.as_str()), Some("c1"));
    answer(
        &mut screen,
        summary_tag,
        summary_reply(&summary.operation_id, false),
    );
    screen.get_by_label("Result");
    screen.get_by_label("Completed · the assistant finished");
    screen.get_by_label("Passed · cargo test -p gui restart · 41s");
    screen.get_by_label("crates/gui/src/restart.rs (+18 −6)");
    screen.get_by_label("Graded when the report is made.");

    answer(
        &mut screen,
        last_tag,
        page_reply(
            &last.operation_id,
            vec![entry(2, "assistant", "the last line")],
            "c2",
            false,
        ),
    );
    // That read was asked before the list said the trial ended, so one more is made after it.
    let (after_tag, after) = pick_transcript(&asked(&mut screen)).expect("read after the end");
    assert_eq!(after.after.as_ref().map(|c| c.as_str()), Some("c2"));
    answer(
        &mut screen,
        after_tag,
        page_reply(&after.operation_id, vec![], "c2", false),
    );
    assert!(
        asked(&mut screen)
            .iter()
            .all(|act| pick_transcript(std::slice::from_ref(act)).is_none()),
        "the conversation is read to its end once, and not again"
    );
    screen.get_by_label("Transcript").click();
    screen.run_steps(2);
    screen.get_by_label("the last line");
    screen.get_by_label("Summary").click();
    screen.run_steps(2);
    screen.get_by_label("Result");
}

// Given: an answer for a trial that was left
// When: another trial is open when it arrives
// Then: the answer is dropped, and only the open trial's lines are shown
#[test]
fn an_answer_for_a_trial_that_was_left_is_dropped() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![
            card("baseline", 1, "running", None),
            card("baseline", 2, "running", None),
        ],
    );
    let (old_tag, old, _) = open_running_trial(&mut screen);
    screen.get_by_label("thr-b").click();
    screen.run_steps(2);
    screen.get_by_label("baseline #2: Running").click();
    let acts = asked(&mut screen);
    let (new_tag, new) = pick_transcript(&acts).expect("the second trial is read");
    assert_eq!(new.trial.index, 2);
    answer(
        &mut screen,
        old_tag,
        page_reply(
            &old.operation_id,
            vec![entry(1, "assistant", "from the first trial")],
            "c1",
            false,
        ),
    );
    assert!(screen.query_by_label("from the first trial").is_none());
    answer(
        &mut screen,
        new_tag,
        page_reply(
            &new.operation_id,
            vec![entry(1, "assistant", "from the second trial")],
            "c9",
            false,
        ),
    );
    screen.get_by_label("from the second trial");
    assert!(screen.query_by_label("from the first trial").is_none());
}

// Given: a conversation with a first input, an answer to a question given twice, and a follow-up
// When: it is drawn
// Then: the input, the answer once (with the question it answers) and the follow-up are each one row
#[test]
fn follow_ups_and_answers_are_each_shown_once() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", None)],
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    let answer_row = |row: u64| {
        json!({"row": row, "offset": 0, "kind": "user", "text": "Use the event",
            "answer_to": {"question": "q-1", "heading": "Which wait?"}})
    };
    answer(
        &mut screen,
        tag,
        page_reply(
            &first.operation_id,
            vec![
                entry(1, "user", "Fix the restart test"),
                entry(2, "assistant", "Which wait should I use?"),
                answer_row(3),
                answer_row(5),
                entry(7, "user", "Also run clippy"),
            ],
            "c1",
            false,
        ),
    );
    assert_eq!(screen.query_all_by_label("Fix the restart test").count(), 1);
    assert_eq!(screen.query_all_by_label("Answer · Which wait?").count(), 1);
    assert_eq!(screen.query_all_by_label("Use the event").count(), 1);
    assert_eq!(screen.query_all_by_label("Also run clippy").count(), 1);
}

// Given: a finished trial, open on its Summary
// When: the person comes back to the window
// Then: the cards and the summary are read again beside what is shown; the conversation, which
//       does not change once its trial ended, is not
#[test]
fn coming_back_to_a_trial_reads_what_may_have_changed() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::Finished,
        vec![finished("baseline", 1, "completed", 5_000)],
    );
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(&mut screen);
    let (summary_tag, summary) = pick_summary(&acts).expect("the summary");
    let (transcript_tag, transcript) = pick_transcript(&acts).expect("the conversation");
    answer(
        &mut screen,
        summary_tag,
        summary_reply(&summary.operation_id, true),
    );
    answer(
        &mut screen,
        transcript_tag,
        page_reply(
            &transcript.operation_id,
            vec![entry(1, "user", "hello")],
            "c1",
            false,
        ),
    );
    screen.get_by_label("Cost");
    screen.get_by_label("$0.84");
    screen.get_by_label("3 of 3 checks passed");
    assert!(asked(&mut screen).is_empty(), "an ended trial is read once");
    come_back(&mut screen);
    let acts = asked(&mut screen);
    assert!(pick_list(&acts).is_some());
    assert!(pick_summary(&acts).is_some());
    assert!(pick_transcript(&acts).is_none());
    screen.get_by_label("$0.84");
}

// ---- the group's notice ------------------------------------------------------------------------

fn notice_screen(
    notice: EvaluationGroupNotice,
    titles: &[(&str, &str)],
) -> Harness<'static, Screen> {
    let mut group = detail(
        EvaluationGroupPhase::Finished,
        vec![member_in(
            "m-a",
            0,
            "thr-b",
            EvaluationMemberPhase::Finished,
        )],
    );
    group.notice = Some(notice);
    open_group(EvaluationFeature::default(), group, titles)
}

fn delivered(run: &str, thread: EvaluationNoticeThread) -> EvaluationGroupNotice {
    EvaluationGroupNotice::Delivered {
        run: run.into(),
        thread,
    }
}

fn found(thread: &str) -> EvaluationNoticeThread {
    EvaluationNoticeThread::Found {
        thread: workbench_protocol::ids::ThreadId::new(thread).unwrap(),
    }
}

const KEPT: &str = "The results are kept in each evaluation's report.";

// Given: each state a notice can be in
// When: the badge is hovered, and in another screen focused with the keyboard
// Then: both show the same detail; each one says what is true (a thread that could not be looked up is
//       not said to be unrecorded), and a not-notified one keeps its reason and the report
#[test]
fn every_notice_is_one_word_with_its_detail_on_hover_and_on_focus() {
    let cases: Vec<(EvaluationGroupNotice, &str, Vec<&str>)> = vec![
        (
            delivered("run-1", found("thr-eval")),
            "Notified",
            vec!["Notified Evaluator thread", "Open run"],
        ),
        (
            delivered("run-1", EvaluationNoticeThread::NotRecorded),
            "Notified",
            vec!["Notified run run-1. Its thread is no longer recorded, so it cannot be opened."],
        ),
        (
            delivered("run-1", EvaluationNoticeThread::Unavailable),
            "Notified",
            vec!["Notified run run-1. Its thread could not be looked up this time."],
        ),
        (
            EvaluationGroupNotice::HostStopped,
            "Not notified",
            vec!["evorch stopped first.", KEPT],
        ),
        (
            EvaluationGroupNotice::NotDelivered {
                reason: "the run ended".into(),
            },
            "Not notified",
            vec!["the run ended", KEPT],
        ),
        (
            EvaluationGroupNotice::Unrecognized { text: "???".into() },
            "Notice unreadable",
            vec![
                "The notice record cannot be read: ???. The results are kept in each evaluation's report.",
            ],
        ),
    ];
    for (notice, word, lines) in cases {
        for by_focus in [false, true] {
            let mut screen = notice_screen(notice.clone(), &[("thr-eval", "Evaluator thread")]);
            let badge = screen.get_by_label(word);
            if by_focus {
                badge.focus();
                screen.event(egui::Event::PointerGone);
            } else {
                badge.hover();
            }
            screen.run_steps(6);
            for line in &lines {
                screen.get_by_label(line);
            }
            if lines.iter().any(|line| line.contains("no longer recorded")) {
                assert!(
                    screen
                        .query_by_label_contains("could not be looked up")
                        .is_none()
                );
            }
        }
    }
}

// Given: a notice for a run of a thread the client has loaded (of project p)
// When: the badge is pressed with the pointer, and in another screen focused and Enter pressed
// Then: each asks to open the notified run (and no other run of the same thread)
#[test]
fn the_notified_badge_opens_the_notified_run_by_pointer_and_by_keyboard() {
    for by_keyboard in [false, true] {
        let mut screen = notice_screen(
            delivered("run-7", found("thr-eval")),
            &[("thr-eval", "Evaluator thread")],
        );
        let badge = screen.get_by_label("Notified");
        if by_keyboard {
            badge.focus();
            screen.run_steps(2);
            screen.key_press(egui::Key::Enter);
        } else {
            badge.click();
        }
        screen.run_steps(2);
        let (pane, project) = screen
            .state_mut()
            .feature
            .as_evaluation_mut()
            .unwrap()
            .take_open_run()
            .expect("a run is to be opened");
        assert_eq!(pane.run.as_str(), "run-7");
        assert_eq!(pane.thread.as_str(), "thr-eval");
        assert_eq!(project.as_ref().map(ProjectId::as_str), Some("p"));
    }
    for notice in [
        delivered("run-7", found("thr-unloaded")),
        delivered("run-7", EvaluationNoticeThread::NotRecorded),
        delivered("run-7", EvaluationNoticeThread::Unavailable),
        EvaluationGroupNotice::HostStopped,
    ] {
        let mut screen = notice_screen(notice, &[]);
        let word = if screen.query_by_label("Notified").is_some() {
            "Notified"
        } else {
            "Not notified"
        };
        screen.get_by_label(word).click();
        screen.run_steps(2);
        assert!(
            screen
                .state_mut()
                .feature
                .as_evaluation_mut()
                .unwrap()
                .take_open_run()
                .is_none()
        );
    }
}

// Given: a finished group whose notice is still on its way
// When: the page is drawn, the group is read, and then the notice arrives
// Then: the page reads itself again while it waits, and stops once the notice is there
#[test]
fn a_finished_group_is_read_until_its_notice_arrives() {
    let mut pending = detail(
        EvaluationGroupPhase::Finished,
        vec![member_in(
            "m-a",
            0,
            "thr-b",
            EvaluationMemberPhase::Finished,
        )],
    );
    pending.notice_pending = true;
    let mut screen = open_group(polling(), pending.clone(), &[]);
    for _ in 0..2 {
        let acts = asked(&mut screen);
        let (tag, get) = pick(&acts, |query| match query {
            EvaluationQuery::GetEvaluation(get) => Some(get.clone()),
            _ => None,
        })
        .expect("the group is read again while the notice is pending");
        answer(
            &mut screen,
            tag,
            group_answer(&get.operation_id, pending.clone()),
        );
    }
    let acts = asked(&mut screen);
    let (tag, get) = pick(&acts, |query| match query {
        EvaluationQuery::GetEvaluation(get) => Some(get.clone()),
        _ => None,
    })
    .unwrap();
    let mut done = pending;
    done.notice_pending = false;
    done.notice = Some(delivered("run-1", EvaluationNoticeThread::NotRecorded));
    answer(&mut screen, tag, group_answer(&get.operation_id, done));
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("Notified");
}

// Given: a group whose first read fails
// When: the person presses Retry
// Then: the failure is said and nothing reads the group by itself; the Retry reads it once and
//       is gone when the group is there
#[test]
fn a_page_that_failed_to_read_has_a_retry_until_it_is_read() {
    let mut screen = screen_of(EvaluationFeature::manual(), None, WIDE);
    answer_first_list(
        &mut screen,
        vec![row_with("g-ok", EvaluationGroupPhase::Finished)],
    );
    screen.get_by_label("g-ok: Finished").click();
    let opened = gets(&asked(&mut screen));
    assert!(screen.query_by_label("Retry").is_none());
    answer(&mut screen, opened[0].0, read_failed());
    screen.get_by_label("the core could not read it");
    assert!(asked(&mut screen).is_empty());

    screen.get_by_label("Retry").click();
    let acts = asked(&mut screen);
    let again = gets(&acts);
    assert_eq!((acts.len(), again.len()), (1, 1), "{acts:?}");
    answer(
        &mut screen,
        again[0].0,
        group_answer(
            &again[0].1.operation_id,
            detail_of("g-ok", EvaluationGroupPhase::Finished, Vec::new()),
        ),
    );
    assert!(screen.query_by_label("Retry").is_none());
}

// Given: a list of groups scrolled through two pages, whose third could not be read
// When: the groups may have changed / Then: that waits, for the rows would move
// When: Retry is pressed there / Then: the groups are read again at once, and once
#[test]
fn a_page_of_groups_that_failed_is_retried_wherever_the_list_is() {
    fn ask_of(acts: &[FeatureAction]) -> (u64, ListEvaluations) {
        let list = acts.iter().find(|act| is_list(act)).expect("a list");
        let Query::Evaluation(EvaluationQuery::ListEvaluations(ask)) = query_of(list) else {
            unreachable!()
        };
        (list.tag, ask.clone())
    }
    let page = |ask: &ListEvaluations, from: usize, next: &str| {
        let rows = (from..from + 40)
            .map(|n| row_with(&format!("g-{n:03}"), EvaluationGroupPhase::Finished))
            .collect();
        let mut reply = list_answer(&ask.operation_id, rows);
        if let FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::List(outcome)))) =
            &mut reply
        {
            outcome.data.as_mut().unwrap().groups.next_cursor =
                Some(workbench_protocol::ids::PageCursor::new(next).unwrap());
        }
        reply
    };
    // Scrolls down until the end of what is held asks for the next page.
    let to_the_next_page = |screen: &mut Harness<'static, Screen>| {
        for _ in 0..40 {
            screen.hover_at(egui::pos2(100.0, 300.0));
            screen.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                source: egui::MouseWheelSource::Wheel,
                delta: egui::vec2(0.0, -400.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            });
            screen.run_steps(4);
            let acts = asked(screen);
            if acts.iter().any(is_list) {
                return ask_of(&acts);
            }
        }
        panic!("the end of the list asked for nothing");
    };
    let mut screen = screen_of(EvaluationFeature::manual(), None, NARROW);
    screen.state_mut().in_pane = true;
    let (tag, first) = ask_of(&asked(&mut screen));
    answer(&mut screen, tag, page(&first, 0, "page-2"));
    let (tag, second) = to_the_next_page(&mut screen);
    assert!(second.page.cursor.is_some());
    answer(&mut screen, tag, page(&second, 40, "page-3"));
    let (tag, third) = to_the_next_page(&mut screen);
    assert!(third.page.cursor.is_some());
    answer(&mut screen, tag, read_failed());
    screen.get_by_label("the core could not read it");

    come_back(&mut screen);
    assert!(
        !asked(&mut screen).iter().any(is_list),
        "it moves the rows the person reads"
    );
    screen.get_by_label("Retry").click();
    let (tag, again) = ask_of(&asked(&mut screen));
    assert!(again.page.cursor.is_none());
    assert!(asked(&mut screen).is_empty());
    answer(&mut screen, tag, page(&again, 0, "page-2"));
    assert!(screen.query_by_label("Retry").is_none());
}

fn lines(from: u64, to: u64) -> Vec<Value> {
    (from..=to)
        .map(|row| entry(row, "assistant", &format!("line {row}")))
        .collect()
}

fn scroll_by(screen: &mut Harness<'static, Screen>, over: &str, delta: f32) {
    screen.get_by_label(over).hover();
    screen.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, delta),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    screen.run_steps(4);
}

fn at_bottom(screen: &mut Harness<'static, Screen>) -> bool {
    screen
        .state_mut()
        .feature
        .as_evaluation_mut()
        .unwrap()
        .trials
        .open
        .as_ref()
        .unwrap()
        .transcript
        .scroll
        .at_bottom
}

fn next_page(
    screen: &mut Harness<'static, Screen>,
    rows: (u64, u64),
    next: &str,
) -> GetEvaluationTranscript {
    let acts = asked(screen);
    let (tag, get) = pick_transcript(&acts).expect("the next page is read");
    answer(
        screen,
        tag,
        page_reply(&get.operation_id, lines(rows.0, rows.1), next, false),
    );
    get
}

// Given: a followed conversation whose window holds twelve lines (at most twenty-four while the
//        reader is above the end), and a reader who scrolled up to its start
// When: newer lines arrive up to twice the window, and then the reader goes back to the end
// Then: while the reader is above the end no line is dropped and the line they read stays where
//       it was; at twice the window no more is read; at the end the oldest lines are dropped and
//       reading goes on
#[test]
fn a_reader_above_the_end_of_a_full_window_keeps_the_lines_they_read() {
    let mut feature = polling();
    feature.trials.caps = super::transcript::Caps {
        entries: 12,
        bytes: usize::MAX / 4,
    };
    let mut screen = member_screen(
        feature,
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", None)],
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    answer(
        &mut screen,
        tag,
        page_reply(&first.operation_id, lines(1, 4), "c1", true),
    );
    for (rows, next, more) in [((5, 8), "c2", true), ((9, 12), "c3", false)] {
        let acts = asked(&mut screen);
        let (tag, get) = pick_transcript(&acts).expect("the next page");
        answer(
            &mut screen,
            tag,
            page_reply(&get.operation_id, lines(rows.0, rows.1), next, more),
        );
    }
    screen.run_steps(4);
    assert!(
        at_bottom(&mut screen),
        "a followed conversation sticks to its end"
    );
    screen.get_by_label("line 12");

    scroll_by(&mut screen, "line 12", 2_000.0);
    assert!(!at_bottom(&mut screen), "the reader went up");
    let before = screen.get_by_label("line 2").rect();

    for (rows, next) in [((13, 16), "c4"), ((17, 20), "c5"), ((21, 24), "c6")] {
        next_page(&mut screen, rows, next);
        screen.run_steps(3);
        let held = screen.get_by_label("line 2").rect();
        assert_eq!(held, before, "the line they read did not move after {next}");
    }
    screen.get_by_label("New lines wait while you read above the end.");
    let acts = asked(&mut screen);
    assert!(
        pick_transcript(&acts).is_none(),
        "twice the window: no more is read"
    );

    scroll_by(&mut screen, "line 2", -20_000.0);
    assert!(at_bottom(&mut screen), "the reader came back to the end");
    let page = next_page(&mut screen, (25, 28), "c7");
    assert_eq!(page.after.as_ref().map(|c| c.as_str()), Some("c6"));
    screen.run_steps(3);
    assert!(
        screen.query_by_label("line 2").is_none(),
        "the oldest lines were dropped"
    );
    screen.get_by_label("line 28");
    screen.get_by_label("Show earlier lines");
}

// Given: a followed conversation opened in the panel, and a reader who scrolled above its end
// When: the trial goes to the whole width, and back to the panel
// Then: the same scroll state is used throughout: the reader stays above the end, so the
//       following stays off, in both places
#[test]
fn a_reader_above_the_end_stays_there_between_the_panel_and_the_whole_width() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", None)],
        WIDEST,
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    answer(
        &mut screen,
        tag,
        page_reply(&first.operation_id, lines(1, 40), "c1", true),
    );
    // One more page of what was written meanwhile ends the reading at the end.
    let acts = asked(&mut screen);
    let (tag, get) = pick_transcript(&acts).expect("the next page");
    answer(
        &mut screen,
        tag,
        page_reply(&get.operation_id, lines(41, 80), "c2", false),
    );
    screen.run_steps(4);
    assert!(
        at_bottom(&mut screen),
        "a followed conversation sticks to its end"
    );

    scroll_by(&mut screen, "line 80", 100_000.0);
    assert!(!at_bottom(&mut screen), "the reader went up");

    for (name, full) in [("Full view", true), ("Back to panel", false)] {
        screen.get_by_label(name).click();
        screen.run_steps(4);
        assert_eq!(evaluation(&screen).trials.full, full);
        assert!(
            !at_bottom(&mut screen),
            "{name}: the reader is still above the end"
        );
    }
}

/// A statement that wraps onto many lines in the panel and onto few in the whole width.
fn wrapping(row: u64) -> String {
    format!("row {row} {}", vec!["wrapping"; 60].join(" "))
}

fn wrapping_rows(from: u64, to: u64) -> Vec<Value> {
    (from..=to)
        .map(|row| entry(row, "assistant", &wrapping(row)))
        .collect()
}

fn scroll_of(screen: &Harness<'static, Screen>) -> super::transcript::Scroll {
    evaluation(screen)
        .trials
        .open
        .as_ref()
        .unwrap()
        .transcript
        .scroll
}

/// Frames, none of which the actions are dropped from, in which the reader stays above the end;
/// `no_read` is set when a full window means that nothing is read while they are there.
fn stays_above_the_end(screen: &mut Harness<'static, Screen>, after: &str, no_read: bool) {
    for step in 0..6 {
        screen.step();
        let acts = std::mem::take(&mut screen.state_mut().frame.actions);
        assert!(
            !scroll_of(screen).at_bottom,
            "{after}, step {step}: the reader is still above the end"
        );
        assert!(
            !no_read || pick_transcript(&acts).is_none(),
            "{after}, step {step}: nothing is read while the reader is above the end"
        );
    }
}

fn wheel_at(screen: &mut Harness<'static, Screen>, row: u64, delta: f32) {
    // The pointer goes to the lower end of the row, which shows even when the row is taller
    // than the view.
    let rect = screen.get_by_label(&wrapping(row)).rect();
    screen.event(egui::Event::PointerMoved(egui::pos2(
        rect.center().x,
        rect.max.y - 4.0,
    )));
    screen.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, delta),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    screen.run_steps(4);
}

// Given: a running trial whose long statements wrap onto many lines in the 300px panel and onto
//        few in the whole width, read in the panel by a reader several screens above its end
//        (the window is at twice its size, so nothing more is read while they are there)
// When: the trial goes to the whole width, where the end of the shorter content is above the
//       place that was read, and back to the panel
// Then: in the first frame and the frames after, the reader is still above the end: no page is
//       dropped, nothing is read, and the statement they read is still at the top of the view;
//       reaching the end by scrolling brings the following back
#[test]
fn a_reader_in_a_long_conversation_stays_above_the_end_when_the_lines_wrap_differently() {
    let mut feature = polling();
    feature.trials.caps = super::transcript::Caps {
        entries: 40,
        bytes: usize::MAX / 4,
    };
    let mut screen = member_screen_on(
        feature,
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", None)],
        WIDEST,
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    let mut rows = wrapping_rows(1, 39);
    rows.push(entry(40, "assistant", "tail"));
    answer(
        &mut screen,
        tag,
        page_reply(&first.operation_id, rows, "c1", true),
    );
    let acts = asked(&mut screen);
    let (tag, next) = pick_transcript(&acts).expect("the next page is read");
    assert!(
        at_bottom(&mut screen),
        "a followed conversation sticks to its end"
    );

    scroll_by(&mut screen, "tail", 2_500.0);
    assert!(!at_bottom(&mut screen), "the reader went up");
    let (read, _) = scroll_of(&screen)
        .anchor
        .expect("the row at the top is known");
    assert!(
        (3..36).contains(&read),
        "the reader is in the middle, at row {read}"
    );
    answer(
        &mut screen,
        tag,
        page_reply(&next.operation_id, lines(41, 80), "c2", false),
    );
    screen.run_steps(3);
    assert!(!at_bottom(&mut screen));
    let transcript = &evaluation(&screen).trials.open.as_ref().unwrap().transcript;
    assert!(transcript.lo == 0 && transcript.pages.len() == 2);
    assert!(pick_transcript(&asked(&mut screen)).is_none());

    for (name, full) in [("Full view", true), ("Back to panel", false)] {
        screen.get_by_label(name).click();
        stays_above_the_end(&mut screen, name, true);
        let transcript = &evaluation(&screen).trials.open.as_ref().unwrap().transcript;
        assert!(
            transcript.lo == 0 && transcript.pages.len() == 2,
            "{name}: no page was dropped"
        );
        assert_eq!(evaluation(&screen).trials.full, full);
        assert_eq!(
            scroll_of(&screen).anchor.map(|(row, _)| row),
            Some(read),
            "{name}: the reader still reads the same statement"
        );
        let rect = screen.get_by_label(&wrapping(read)).rect();
        assert!(
            rect.max.y > 0.0 && rect.min.y < 600.0,
            "{name}: that statement is in view"
        );
    }

    wheel_at(&mut screen, read, -100_000.0);
    assert!(at_bottom(&mut screen), "the reader came back to the end");
    let page = next_page(&mut screen, (81, 81), "c3");
    assert_eq!(page.after.as_ref().map(|c| c.as_str()), Some("c2"));
    screen.run_steps(3);
    assert!(
        evaluation(&screen)
            .trials
            .open
            .as_ref()
            .unwrap()
            .transcript
            .lo
            > 0,
        "at the end the oldest pages are dropped again"
    );
}

// Given: a running trial of long statements in the panel, and a reader at its end
// When: the trial goes to the whole width and back, and a new page arrives each time
// Then: the reader is at the end throughout and the new lines are followed
#[test]
fn a_reader_at_the_end_of_a_long_conversation_keeps_following_between_the_panel_and_the_whole_width()
 {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", None)],
        WIDEST,
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    answer(
        &mut screen,
        tag,
        page_reply(&first.operation_id, wrapping_rows(1, 40), "c1", false),
    );
    assert!(at_bottom(&mut screen));
    for (next, name) in (41..).zip(["Full view", "Back to panel"]) {
        screen.get_by_label(name).click();
        screen.run_steps(4);
        assert!(at_bottom(&mut screen), "{name}: the reader is at the end");
        next_page(&mut screen, (next, next), &format!("c{next}"));
        screen.run_steps(4);
        assert!(at_bottom(&mut screen), "{name}: the new line is followed");
        let rect = screen.get_by_label(&format!("line {next}")).rect();
        assert!(rect.max.y <= 600.0, "{name}: the new line is in view");
    }
}

// Given: a running trial of three long statements that scroll in the panel but fit the whole
//        width, and a reader above its end
// When: the trial goes to the whole width
// Then: the reader stays where they are, not following, until they ask for the latest: Back to
//       latest brings the following back even though there is nothing to scroll
#[test]
fn a_reader_above_the_end_of_a_conversation_that_fits_the_whole_width_comes_back_by_asking() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", None)],
        WIDEST,
    );
    let (tag, first, _) = open_running_trial(&mut screen);
    answer(
        &mut screen,
        tag,
        page_reply(&first.operation_id, wrapping_rows(1, 3), "c1", false),
    );
    assert!(at_bottom(&mut screen));
    wheel_at(&mut screen, 3, 100_000.0);
    assert!(!at_bottom(&mut screen), "the reader went up");

    screen.get_by_label("Full view").click();
    stays_above_the_end(&mut screen, "Full view", false);
    screen.get_by_label("Back to latest").click();
    screen.run_steps(4);
    assert!(
        at_bottom(&mut screen),
        "asked for the end, the reader is there"
    );
}

fn verified(label: &str, index: u32, status: &str, passed: Option<bool>) -> EvaluationTrialCard {
    let mut card = serde_json::to_value(finished(label, index, status, 182_000)).unwrap();
    card["outcome"]["verification_passed"] = json!(passed);
    serde_json::from_value(card).unwrap()
}

// Given: finished trials: one that completed and passed its verify, one that completed but failed
//        it, one that failed, and one with no verify command
// When: the cards are drawn
// Then: each shows its turns and, when a verify ran, what it said, apart from its state word; a
//       completed trial that failed its verify says so
#[test]
fn a_finished_card_shows_its_turns_and_what_its_verify_said() {
    let screen = member_screen(
        EvaluationFeature::default(),
        EvaluationMemberPhase::Finished,
        vec![
            verified("baseline", 1, "completed", Some(true)),
            verified("baseline", 2, "completed", Some(false)),
            verified("candidate", 1, "failed", Some(false)),
            verified("candidate", 2, "completed", None),
        ],
    );
    screen.get_by_label("baseline #2: Completed");
    assert_eq!(
        screen
            .query_all_by_label("4 turns · 182k tokens · 31 tool calls · 6m 12s")
            .count(),
        4
    );
    assert_eq!(screen.query_all_by_label("verify passed").count(), 1);
    assert_eq!(screen.query_all_by_label("verify failed").count(), 2);
    let failed = screen.get_by_label("baseline #2: Completed").rect();
    let word = screen
        .query_all_by_label("verify failed")
        .map(|node| node.rect())
        .find(|rect| failed.contains_rect(*rect))
        .expect("the completed card says its verify failed");
    assert!(word.height() > 0.0);
}

fn summary_screen(patch: impl FnOnce(&mut Value)) -> Harness<'static, Screen> {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::Finished,
        vec![finished("baseline", 1, "completed", 5_000)],
    );
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(&mut screen);
    let (summary_tag, summary) = pick_summary(&acts).expect("the summary");
    answer(
        &mut screen,
        summary_tag,
        summary_reply_with(&summary.operation_id, false, patch),
    );
    screen
}

// Given: a summary whose diff was never recorded, one whose diff is there and empty, one whose
//        diff was read only in part, and one whose diff cannot be used
// When: the Changed files part is drawn
// Then: only a diff that is there, whole and empty says that no files changed; the others say what
//       is true of the diff
#[test]
fn no_files_changed_is_said_only_of_a_diff_that_is_there_whole_and_empty() {
    let empty = |value: &mut Value| value["changed_files"] = json!([]);
    let screen = summary_screen(|value| {
        empty(value);
        value["diff"] = json!("missing");
    });
    screen.get_by_label("The diff was not recorded.");
    assert!(screen.query_by_label("No files changed.").is_none());

    let screen = summary_screen(empty);
    screen.get_by_label("No files changed.");
    assert!(
        screen
            .query_by_label("The diff was not recorded.")
            .is_none()
    );

    let screen = summary_screen(|value| {
        empty(value);
        value["changed_files_complete"] = json!(false);
    });
    screen.get_by_label("The list may be partial.");
    assert!(screen.query_by_label("No files changed.").is_none());

    let screen = summary_screen(|value| {
        empty(value);
        value["diff"] = json!("problem");
        value["diff_problem"] = json!("io");
        value["changed_files_complete"] = json!(false);
    });
    assert!(screen.query_by_label("No files changed.").is_none());
    assert!(
        screen
            .query_by_label("The diff was not recorded.")
            .is_none()
    );
}

// Given: a finished trial open on its Summary, on the thread's Trials tab
// When: "Open the report" is pressed
// Then: the Report tab is in front and no trial is open
#[test]
fn open_the_report_brings_the_report_tab_to_the_front_and_closes_the_trial() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::Finished,
        vec![finished("baseline", 1, "completed", 5_000)],
    );
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(&mut screen);
    let (summary_tag, summary) = pick_summary(&acts).expect("the summary");
    answer(
        &mut screen,
        summary_tag,
        summary_reply(&summary.operation_id, true),
    );
    screen.get_by_label_contains("Open the report").click();
    screen.run_steps(4);
    let feature = screen.state().feature.as_evaluation().unwrap();
    assert!(feature.trials.open.is_none(), "the trial closed");
    assert_eq!(feature.member_tab, MemberTab::Report);
    assert!(screen.query_by_label("Summary").is_none());
    assert!(screen.query_by_label("baseline #1: Completed").is_none());
}

// Given: a running trial with a conversation read out
// When: the list says the trial ended, and then the read that was out answers: nothing more to read
// Then: that answer does not finish the reading, because it was asked before the end; the
//       conversation is read once more from the same cursor, and the last line it gets is shown
#[test]
fn a_read_asked_before_the_end_does_not_finish_the_reading() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::RunningTrials,
        vec![card("baseline", 1, "running", Some(100))],
    );
    let (tag, first, opened) = open_running_trial(&mut screen);
    answer(
        &mut screen,
        tag,
        page_reply(
            &first.operation_id,
            vec![entry(1, "assistant", "all done")],
            "c1",
            true,
        ),
    );
    let acts = asked(&mut screen);
    let (out_tag, out) = pick_transcript(&acts).expect("the next page is out");
    let (list_tag, list) = pick_list(&opened).expect("the list is read again");
    answer(
        &mut screen,
        list_tag,
        trials_reply(
            &list.operation_id,
            EvaluationMemberPhase::Finished,
            vec![finished("baseline", 1, "completed", 182_000)],
        ),
    );
    assert!(
        pick_transcript(&asked(&mut screen)).is_none(),
        "a read is already out"
    );
    answer(
        &mut screen,
        out_tag,
        page_reply(&out.operation_id, vec![], "c1", false),
    );
    let acts = asked(&mut screen);
    let (again_tag, again) = pick_transcript(&acts).expect("read once more after the end");
    assert_eq!(again.after.as_ref().map(|c| c.as_str()), Some("c1"));
    answer(
        &mut screen,
        again_tag,
        page_reply(
            &again.operation_id,
            vec![entry(2, "assistant", "the last line")],
            "c2",
            false,
        ),
    );
    assert!(
        pick_transcript(&asked(&mut screen)).is_none(),
        "the conversation is read to its end once the read after the end answered"
    );
    screen.get_by_label("Transcript").click();
    screen.run_steps(2);
    screen.get_by_label("the last line");
}

// ---- a trial left and opened again; what is read again beside the groups ------------------------

/// The summary and conversation reads of one open trial, left waiting.
struct OpenReads {
    summary: (u64, GetEvaluationTrial),
    transcript: (u64, GetEvaluationTranscript),
}

/// Brings the Trials tab of the member's page to the front.
fn open_trials_tab(screen: &mut Harness<'static, Screen>) {
    screen.get_by_label("Trials 2").click();
    screen.run_steps(2);
}

/// A screen wide enough for the groups to keep their column beside an opened trial's panel.
const WIDEST: egui::Vec2 = egui::vec2(1300.0, 600.0);

/// `g-ok` with its member `thr-b` and one finished trial, in a screen wide enough to keep the
/// groups' rows beside an opened trial, with `g-b` beside it.
fn two_groups() -> Harness<'static, Screen> {
    let feature = EvaluationFeature {
        poll: Duration::ZERO,
        ..EvaluationFeature::manual()
    };
    let mut screen = screen_of(feature, None, WIDEST);
    answer_first_list(
        &mut screen,
        vec![
            row_with("g-ok", EvaluationGroupPhase::Finished),
            row_with("g-b", EvaluationGroupPhase::Finished),
        ],
    );
    screen
}

/// Opens `g-ok`, its member and its trial, and answers the group and the cards; the summary and
/// the conversation of the trial are the reads returned, unanswered.
fn open_trial_a(screen: &mut Harness<'static, Screen>) -> OpenReads {
    screen.get_by_label("g-ok: Finished").click();
    let opened = gets(&asked(screen));
    answer(
        screen,
        opened[0].0,
        group_answer(
            &opened[0].1.operation_id,
            detail(
                EvaluationGroupPhase::Finished,
                vec![member_in(
                    "m-a",
                    0,
                    "thr-b",
                    EvaluationMemberPhase::Finished,
                )],
            ),
        ),
    );
    screen.get_by_label("thr-b: Finished").click();
    let acts = asked(screen);
    let (tag, list) = pick_list(&acts).expect("the trials are read");
    answer(
        screen,
        tag,
        trials_reply(
            &list.operation_id,
            EvaluationMemberPhase::Finished,
            vec![finished("baseline", 1, "completed", 5_000)],
        ),
    );
    open_trials_tab(screen);
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(screen);
    OpenReads {
        summary: pick_summary(&acts).expect("the summary"),
        transcript: pick_transcript(&acts).expect("the conversation"),
    }
}

/// Leaves for `g-b` and comes back to the same trial of the same member: the reads it asks for
/// the second time.
fn open_trial_again(screen: &mut Harness<'static, Screen>) -> OpenReads {
    screen.get_by_label("g-b: Finished").click();
    let other = gets(&asked(screen));
    answer(
        screen,
        other[0].0,
        group_answer(
            &other[0].1.operation_id,
            detail_of("g-b", EvaluationGroupPhase::Finished, Vec::new()),
        ),
    );
    screen.get_by_label("g-ok: Finished").click();
    let back = gets(&asked(screen));
    assert_eq!(back.len(), 1, "{back:?}");
    answer(
        screen,
        back[0].0,
        group_answer(
            &back[0].1.operation_id,
            detail(
                EvaluationGroupPhase::Finished,
                vec![member_in(
                    "m-a",
                    0,
                    "thr-b",
                    EvaluationMemberPhase::Finished,
                )],
            ),
        ),
    );
    screen.get_by_label("thr-b: Finished").click();
    let acts = asked(screen);
    let (tag, list) = pick_list(&acts).expect("the trials are read again");
    answer(
        screen,
        tag,
        trials_reply(
            &list.operation_id,
            EvaluationMemberPhase::Finished,
            vec![finished("baseline", 1, "completed", 5_000)],
        ),
    );
    open_trials_tab(screen);
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(screen);
    OpenReads {
        summary: pick_summary(&acts).expect("the summary again"),
        transcript: pick_transcript(&acts).expect("the conversation again"),
    }
}

// Given: a trial open whose summary and conversation reads are out, left for another group and
//        opened again from the same thread
// When: the first reads fail, for the first time, after the second were asked
// Then: the trial is still loading: no failure is shown, nothing more is asked, and the second
//       reads fill it when they answer
#[test]
fn a_failure_for_a_trial_left_does_not_fail_the_same_trial_opened_again() {
    let mut screen = two_groups();
    let first = open_trial_a(&mut screen);
    let second = open_trial_again(&mut screen);
    assert_ne!(first.summary.1.operation_id, second.summary.1.operation_id);
    assert_ne!(
        first.transcript.1.operation_id,
        second.transcript.1.operation_id
    );

    answer(&mut screen, first.summary.0, read_failed());
    answer(&mut screen, first.transcript.0, read_failed());
    screen.get_by_label("Loading the summary…");
    assert!(
        screen
            .query_by_label("the core could not read it")
            .is_none()
    );
    screen.get_by_label("Transcript").click();
    screen.run_steps(2);
    assert!(
        screen
            .query_by_label("the core could not read it")
            .is_none()
    );
    assert!(asked(&mut screen).is_empty(), "nothing more is asked");

    answer(
        &mut screen,
        second.transcript.0,
        page_reply(
            &second.transcript.1.operation_id,
            vec![entry(1, "user", "from the second reading")],
            "c1",
            false,
        ),
    );
    screen.get_by_label("from the second reading");
    screen.get_by_label("Summary").click();
    screen.run_steps(2);
    answer(
        &mut screen,
        second.summary.0,
        summary_reply(&second.summary.1.operation_id, true),
    );
    screen.get_by_label("Cost");
    assert!(asked(&mut screen).is_empty());
}

// Given: the same
// When: the first reads answer, for the first time, with data
// Then: the data is dropped, the trial is still loading, and the second reads show their own
#[test]
fn an_answer_for_a_trial_left_is_dropped_when_it_is_opened_again() {
    let mut screen = two_groups();
    let first = open_trial_a(&mut screen);
    let second = open_trial_again(&mut screen);

    answer(
        &mut screen,
        first.summary.0,
        summary_reply(&first.summary.1.operation_id, true),
    );
    answer(
        &mut screen,
        first.transcript.0,
        page_reply(
            &first.transcript.1.operation_id,
            vec![entry(1, "user", "from the first reading")],
            "c1",
            false,
        ),
    );
    screen.get_by_label("Loading the summary…");
    assert!(screen.query_by_label("Cost").is_none());
    screen.get_by_label("Transcript").click();
    screen.run_steps(2);
    assert!(screen.query_by_label("from the first reading").is_none());

    answer(
        &mut screen,
        second.transcript.0,
        page_reply(
            &second.transcript.1.operation_id,
            vec![entry(1, "user", "from the second reading")],
            "c1",
            false,
        ),
    );
    screen.get_by_label("from the second reading");
    screen.get_by_label("Summary").click();
    screen.run_steps(2);
    answer(
        &mut screen,
        second.summary.0,
        summary_reply(&second.summary.1.operation_id, true),
    );
    screen.get_by_label("Cost");
}

// Given: a finished trial whose conversation could not be read
// When: the person comes back to the window, and then presses Retry
// Then: nothing reads it again before; the Retry, which is there only while a read failed, reads
//       it from the start
#[test]
fn a_conversation_that_failed_to_read_has_a_retry_until_it_is_read() {
    let mut screen = member_screen(
        polling(),
        EvaluationMemberPhase::Finished,
        vec![finished("baseline", 1, "completed", 5_000)],
    );
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(&mut screen);
    let (first_tag, first) = pick_transcript(&acts).expect("the conversation");
    let (summary_tag, summary) = pick_summary(&acts).expect("the summary");
    answer(
        &mut screen,
        summary_tag,
        summary_reply(&summary.operation_id, true),
    );
    assert!(screen.query_by_label("Retry").is_none());
    answer(&mut screen, first_tag, read_failed());
    assert!(asked(&mut screen).is_empty());

    screen.get_by_label("Retry").click();
    let acts = asked(&mut screen);
    assert_eq!(acts.len(), 1, "only what failed is read again: {acts:?}");
    let (tag, second) = pick_transcript(&acts).expect("the conversation from the start");
    assert_ne!(first.operation_id, second.operation_id);
    assert!(second.after.is_none());
    answer(
        &mut screen,
        tag,
        page_reply(
            &second.operation_id,
            vec![entry(1, "user", "the conversation")],
            "c1",
            false,
        ),
    );
    screen.get_by_label("Transcript").click();
    screen.run_steps(2);
    screen.get_by_label("the conversation");
    assert!(screen.query_by_label("Retry").is_none());
}

// Given: a member that has finished or still runs, on a screen with the groups beside its page
// When: the person comes back to the window
// Then: the groups, the group, the report and the trials are read again, once each, and the page
//       stays as it was meanwhile
#[test]
fn beside_the_groups_coming_back_reads_all_that_is_shown_once() {
    for (phase, state) in [
        (EvaluationMemberPhase::Finished, "finished"),
        (EvaluationMemberPhase::RunningTrials, "running"),
    ] {
        let feature = EvaluationFeature {
            poll: Duration::from_secs(86_400),
            ..EvaluationFeature::manual()
        };
        let cards = vec![card("baseline", 1, state, None)];
        let mut screen = member_screen_on(feature, phase, cards, WIDE);
        let (tag, report) = {
            let state = screen.state().feature.as_evaluation().unwrap();
            let request = state.report_request.clone().unwrap();
            let tag = *state
                .pending
                .iter()
                .find(|(_, pending)| matches!(pending, super::Pending::Report { .. }))
                .unwrap()
                .0;
            (tag, request)
        };
        answer(
            &mut screen,
            tag,
            report_answer(&report.operation_id, "the report"),
        );
        assert!(asked(&mut screen).is_empty());
        come_back(&mut screen);
        let acts = asked(&mut screen);
        assert!(acts.iter().any(is_list), "{acts:?}");
        assert!(!gets(&acts).is_empty(), "{acts:?}");
        assert!(has_report_ask(&acts), "{acts:?}");
        assert!(pick_list(&acts).is_some(), "{acts:?}");
        assert_eq!(acts.len(), 4, "{acts:?}");
        assert!(screen.query_by_label("Loading…").is_none());
        assert!(screen.query_by_label("Refresh").is_none());
    }
}

// Given: a group in the list that runs and is not the open one
// When: its time has come / Then: the groups are read again in place, one read at a time, until
//       none of them runs
#[test]
fn a_running_group_in_the_list_has_the_groups_read_again() {
    let mut screen = screen_of(
        EvaluationFeature {
            poll: Duration::ZERO,
            ..EvaluationFeature::manual()
        },
        None,
        WIDE,
    );
    answer_first_list(
        &mut screen,
        vec![row_with("g-a", EvaluationGroupPhase::Running)],
    );
    let acts = asked(&mut screen);
    let [list] = acts.as_slice() else {
        panic!("one read of the groups was expected, got {acts:?}");
    };
    let Query::Evaluation(EvaluationQuery::ListEvaluations(get)) = query_of(list) else {
        panic!("the groups were expected");
    };
    screen.get_by_label("g-a: Running");
    assert!(screen.query_by_label("Loading…").is_none());
    let done = vec![row_with("g-a", EvaluationGroupPhase::Finished)];
    answer(&mut screen, list.tag, list_answer(&get.operation_id, done));
    screen.get_by_label("g-a: Finished");
    assert!(asked(&mut screen).is_empty());
}

// Given: the groups on screen / When: a run's eval_start is committed, and another tool's call
// Then: the groups are read again once, for the first only
#[test]
fn a_started_evaluation_has_the_groups_read_again() {
    let mut screen = screen_of(EvaluationFeature::manual(), None, WIDE);
    answer_first_list(
        &mut screen,
        vec![row_with("g-a", EvaluationGroupPhase::Finished)],
    );
    let feature = &mut screen.state_mut().feature;
    feature.event(&tool_committed("t1", "shell"));
    assert!(asked(&mut screen).is_empty());
    let feature = &mut screen.state_mut().feature;
    feature.event(&tool_committed("t1", "eval_start"));
    feature.event(&tool_committed("t1", "eval_start"));
    let acts = asked(&mut screen);
    assert!(acts.len() == 1 && is_list(&acts[0]), "{acts:?}");
}

// ---- the thread's tabs, the trial's panel, the whole-width view and the rail --------------------

/// A member of `g-ok` with the counts its Trials tab shows.
fn counted(phase: EvaluationMemberPhase, planned: u32, running: u32) -> EvaluationMemberSummary {
    let mut member = member_in("m-a", 0, "thr-b", phase);
    member.trials.planned = planned;
    member.trials.running = running;
    member
}

fn press(screen: &mut Harness<'static, Screen>, key: egui::Key) {
    screen.key_press(key);
    screen.run_steps(2);
}

fn evaluation<'a>(screen: &'a Harness<'static, Screen>) -> &'a EvaluationFeature {
    screen.state().feature.as_evaluation().unwrap()
}

/// What the trials list says of the open one, if any: the label and number it was opened by.
fn open_trial_of(screen: &Harness<'static, Screen>) -> Option<(String, u32)> {
    evaluation(screen)
        .trials
        .open
        .as_ref()
        .map(|open| (open.key.trial.label.clone(), open.key.trial.index))
}

fn two_cards() -> Vec<EvaluationTrialCard> {
    vec![
        finished("baseline", 1, "completed", 5_000),
        finished("baseline", 2, "completed", 6_000),
    ]
}

// Given: a member of six trials, one running, opened from its group
// When: its page is drawn, and then the Trials tab is pressed
// Then: the Report is in front first and the tab says "Trials 6 · 1 running"; the cards only
//       appear on the Trials tab, and the Report tab brings the report back
#[test]
fn a_thread_opens_on_its_report_and_its_trials_are_a_tab_that_counts_them() {
    let phase = EvaluationMemberPhase::RunningTrials;
    let member = counted(phase, 6, 1);
    let mut screen = open_group(
        polling(),
        detail(EvaluationGroupPhase::Running, vec![member.clone()]),
        &[],
    );
    screen
        .get_by_label(&format!("thr-b: {}", member_phase_label(phase)))
        .click();
    let acts = asked(&mut screen);
    let (tag, list) = pick_list(&acts).expect("the trials are read");
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Trials(ready(
            &list.operation_id,
            EvaluationMemberTrials {
                member,
                trials: vec![card("baseline", 1, "running", Some(10))],
                trials_omitted: 0,
                trials_unlisted: 0,
            },
        ))))),
    );
    screen.get_by_label("Trials 6 · 1 running");
    assert_eq!(evaluation(&screen).member_tab, MemberTab::Report);
    assert!(screen.query_by_label("baseline #1: Running").is_none());

    screen.get_by_label("Trials 6 · 1 running").click();
    screen.run_steps(2);
    screen.get_by_label("baseline #1: Running");
    screen.get_by_label("Report").click();
    screen.run_steps(2);
    assert!(screen.query_by_label("baseline #1: Running").is_none());
}

// Given: a member's Trials tab, on a screen where the groups keep a rail beside a panel (1000
//        wide), and on one where they keep their column (1300)
// When: a trial is pressed
// Then: it opens in a panel at the right of the page; at 1000 the groups are a rail with
//       "Show groups", at 1300 their row keeps its width
#[test]
fn a_trial_opens_in_a_panel_beside_the_page_and_the_groups_shrink_only_when_they_must() {
    for (size, rail) in [(WIDE, true), (WIDEST, false)] {
        let mut screen = member_screen_on(
            polling(),
            EvaluationMemberPhase::Finished,
            two_cards(),
            size,
        );
        let row = screen.get_by_label("g-ok: Finished").rect();
        assert!(
            (row.width() - 280.0).abs() < 40.0,
            "the row at {size:?}: {row:?}"
        );
        screen.get_by_label("baseline #1: Completed").click();
        asked(&mut screen);
        screen.get_by_label("Close trial");
        screen.get_by_label("Full view");
        screen.get_by_label("Summary");
        if rail {
            screen.get_by_label("Show groups");
            assert!(screen.query_by_label("g-ok: Finished").is_none());
        } else {
            assert_eq!(
                screen.get_by_label("g-ok: Finished").rect().width(),
                row.width()
            );
            assert!(screen.query_by_label("Show groups").is_none());
        }
        screen.get_by_label("baseline #2: Completed");
    }
}

// Given: a trial open in the panel of a screen 1000 wide
// When: its close button is pressed
// Then: the trial is closed and the groups are a column again
#[test]
fn closing_the_panel_gives_the_groups_their_column_back() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDE,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    assert!(screen.query_by_label("g-ok: Finished").is_none());
    screen.get_by_label("Close trial").click();
    screen.run_steps(2);
    assert_eq!(open_trial_of(&screen), None);
    screen.get_by_label("g-ok: Finished");
}

// Given: two finished trials, the first open in the panel and the pointer on the page
// When: the down arrow is pressed, and then the up arrow, and then the up arrow at the first one
// Then: the next trial's summary and conversation are read, then the first's again, and at the
//       end nothing happens
#[test]
fn the_arrows_move_to_the_next_and_the_previous_trial() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    press(&mut screen, egui::Key::ArrowDown);
    let acts = asked(&mut screen);
    assert_eq!(pick_summary(&acts).expect("the summary").1.trial.index, 2);
    assert_eq!(
        pick_transcript(&acts)
            .expect("the conversation")
            .1
            .trial
            .index,
        2
    );
    assert_eq!(open_trial_of(&screen), Some(("baseline".into(), 2)));
    press(&mut screen, egui::Key::ArrowDown);
    assert_eq!(open_trial_of(&screen), Some(("baseline".into(), 2)));
    assert!(asked(&mut screen).is_empty(), "nothing after the last one");
    press(&mut screen, egui::Key::ArrowUp);
    assert_eq!(open_trial_of(&screen), Some(("baseline".into(), 1)));
}

// Given: a trial open in the panel
// When: the whole-width view is asked for and the down arrow moves to the next trial
// Then: the view stays whole-width; its button, and Escape, bring the panel back, and Escape
//       again closes the trial
#[test]
fn the_whole_width_view_is_kept_across_trials_and_escape_steps_back() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    screen.get_by_label("Full view").click();
    screen.run_steps(2);
    assert!(evaluation(&screen).trials.full);
    screen.get_by_label("Show groups");
    assert!(screen.query_by_label("baseline #2: Completed").is_none());

    press(&mut screen, egui::Key::ArrowDown);
    assert!(evaluation(&screen).trials.full);
    assert_eq!(open_trial_of(&screen), Some(("baseline".into(), 2)));

    screen.get_by_label("Back to panel").click();
    screen.run_steps(2);
    assert!(!evaluation(&screen).trials.full);
    screen.get_by_label("baseline #1: Completed");

    screen.get_by_label("Full view").click();
    screen.run_steps(2);
    press(&mut screen, egui::Key::Escape);
    assert!(!evaluation(&screen).trials.full);
    assert!(open_trial_of(&screen).is_some());
    press(&mut screen, egui::Key::Escape);
    assert_eq!(open_trial_of(&screen), None);
}

// Given: a card pressed with the pointer, which stays over the card
// When: the down arrow, then Escape are pressed
// Then: the next trial is read, and the panel closes
#[test]
fn a_card_pressed_leaves_the_keys_to_the_panel() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    press(&mut screen, egui::Key::ArrowDown);
    assert!(pick_summary(&asked(&mut screen)).is_some());
    press(&mut screen, egui::Key::Escape);
    assert_eq!(open_trial_of(&screen), None);
}

// Given: a trial open, the pointer on the tab, and a text field that had the focus when the last
//        drawing ended (Escape takes the focus away before the page sees the key)
// When: Escape is pressed
// Then: the trial stays open; the next Escape, with no field remembered, closes it
#[test]
fn escape_that_ends_a_text_fields_focus_does_not_close_the_trial() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    screen
        .state_mut()
        .feature
        .as_evaluation_mut()
        .unwrap()
        .text_focus_seen = true;
    press(&mut screen, egui::Key::Escape);
    assert!(open_trial_of(&screen).is_some());
    press(&mut screen, egui::Key::Escape);
    assert_eq!(open_trial_of(&screen), None);
}

// Given: a trial open and the pointer gone from the window
// When: Escape and the down arrow are pressed
// Then: the trial stays as it is and nothing is asked
#[test]
fn the_keys_do_nothing_while_the_pointer_is_not_on_the_tab() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    screen.event(egui::Event::PointerGone);
    screen.run_steps(2);
    press(&mut screen, egui::Key::ArrowDown);
    press(&mut screen, egui::Key::Escape);
    assert_eq!(open_trial_of(&screen), Some(("baseline".into(), 1)));
    assert!(asked(&mut screen).is_empty());
}

// Given: a trial open in a tab shorter than its page, scrolled down by the tab's own scroll area
// When: the pointer is on the lower part of the tab, and Escape is pressed
// Then: the trial closes, as it does before the page is scrolled
#[test]
fn the_keys_work_on_a_tab_scrolled_down() {
    let mut screen = summary_screen(|value| {
        let files: Vec<Value> = (0..40)
            .map(|n| {
                json!({"path": format!("crates/gui/src/file_{n}.rs"), "path_exact": true,
                    "added": 1, "removed": 0, "binary": false})
            })
            .collect();
        value["changed_files"] = json!(files);
    });
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(700.0, 300.0));
    screen.run_steps(2);
    let top = screen.get_by_label("‹ Groups").rect().min.y;
    screen.event(egui::Event::PointerMoved(egui::pos2(350.0, 150.0)));
    screen.run_steps(2);
    screen.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, -2_000.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    screen.run_steps(6);
    assert!(
        screen.get_by_label("‹ Groups").rect().min.y < top - 100.0,
        "the tab scrolled down"
    );
    screen.event(egui::Event::PointerMoved(egui::pos2(350.0, 290.0)));
    screen.run_steps(2);
    assert!(open_trial_of(&screen).is_some());
    press(&mut screen, egui::Key::Escape);
    assert_eq!(open_trial_of(&screen), None);
}

/// Opens baseline #1 and, with the reads left unanswered, goes down to #2 and up to #1 again:
/// the reads of the first opening, and of the second.
fn leave_and_return_by_the_arrows(screen: &mut Harness<'static, Screen>) -> (OpenReads, OpenReads) {
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(screen);
    let first = OpenReads {
        summary: pick_summary(&acts).expect("the summary"),
        transcript: pick_transcript(&acts).expect("the conversation"),
    };
    press(screen, egui::Key::ArrowDown);
    asked(screen);
    press(screen, egui::Key::ArrowUp);
    let acts = asked(screen);
    let second = OpenReads {
        summary: pick_summary(&acts).expect("the summary again"),
        transcript: pick_transcript(&acts).expect("the conversation again"),
    };
    (first, second)
}

fn finish_second_reading(screen: &mut Harness<'static, Screen>, second: OpenReads) {
    screen.get_by_label("Transcript").click();
    screen.run_steps(2);
    answer(
        screen,
        second.transcript.0,
        page_reply(
            &second.transcript.1.operation_id,
            vec![entry(1, "user", "from the second reading")],
            "c1",
            false,
        ),
    );
    screen.get_by_label("from the second reading");
    screen.get_by_label("Summary").click();
    screen.run_steps(2);
    answer(
        screen,
        second.summary.0,
        summary_reply(&second.summary.1.operation_id, true),
    );
    screen.get_by_label("Cost");
}

// Given: trial A open, its reads left unanswered, then B and A again by the arrows
// When: the reads of A's first opening fail, for the first time
// Then: A is still loading: no failure is shown, nothing more is asked, and the second reads
//       fill it
#[test]
fn a_failure_for_a_trial_left_by_the_arrows_does_not_fail_it_opened_again() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    let (first, second) = leave_and_return_by_the_arrows(&mut screen);
    answer(&mut screen, first.summary.0, read_failed());
    answer(&mut screen, first.transcript.0, read_failed());
    assert!(
        screen
            .query_by_label("the core could not read it")
            .is_none()
    );
    screen.get_by_label("Loading the summary…");
    assert!(asked(&mut screen).is_empty(), "nothing more is asked");
    finish_second_reading(&mut screen, second);
}

// Given: the same
// When: the reads of A's first opening answer with data, for the first time
// Then: the data is dropped and A is still loading; the second reads show their own
#[test]
fn an_answer_for_a_trial_left_by_the_arrows_is_dropped_when_it_is_opened_again() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    let (first, second) = leave_and_return_by_the_arrows(&mut screen);
    answer(
        &mut screen,
        first.summary.0,
        summary_reply(&first.summary.1.operation_id, true),
    );
    answer(
        &mut screen,
        first.transcript.0,
        page_reply(
            &first.transcript.1.operation_id,
            vec![entry(1, "user", "from the first reading")],
            "c1",
            false,
        ),
    );
    screen.get_by_label("Loading the summary…");
    assert!(screen.query_by_label("Cost").is_none());
    screen.get_by_label("Transcript").click();
    screen.run_steps(2);
    assert!(screen.query_by_label("from the first reading").is_none());
    finish_second_reading(&mut screen, second);
}

// Given: a trial open with its summary and conversation reads unanswered, closed by the panel's
//        button, and opened again
// When: the reads of the first opening fail, for the first time
// Then: the trial is still loading and nothing more is asked
#[test]
fn a_failure_for_a_trial_closed_does_not_fail_it_opened_again() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDEST,
    );
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(&mut screen);
    let summary = pick_summary(&acts).expect("the summary");
    let transcript = pick_transcript(&acts).expect("the conversation");
    screen.get_by_label("Close trial").click();
    screen.run_steps(2);
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(&mut screen);
    let again = OpenReads {
        summary: pick_summary(&acts).expect("the summary again"),
        transcript: pick_transcript(&acts).expect("the conversation again"),
    };
    answer(&mut screen, summary.0, read_failed());
    answer(&mut screen, transcript.0, read_failed());
    assert!(
        screen
            .query_by_label("the core could not read it")
            .is_none()
    );
    assert!(asked(&mut screen).is_empty());
    finish_second_reading(&mut screen, again);
}

// Given: groups beside an opened trial on a screen 1000 wide, where they are a rail of dots
// When: a dot is pressed, and "Show groups" is pressed and a row of the list chosen
// Then: the dot opens its group, the button lays the rows over the page and Escape, a press
//       outside and the button again close them, and a row opens its group and closes them
#[test]
fn the_rail_has_a_dot_for_each_group_and_a_button_that_lays_the_rows_over_the_page() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDE,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    screen.get_by_label("Open g-ok: Finished");
    assert!(screen.query_by_label("g-ok: Finished").is_none());

    screen.get_by_label("Show groups").click();
    screen.run_steps(2);
    screen.get_by_label("g-ok: Finished");
    screen.get_by_label("Hide groups").click();
    screen.run_steps(2);
    assert!(screen.query_by_label("g-ok: Finished").is_none());

    screen.get_by_label("Show groups").click();
    screen.run_steps(2);
    press(&mut screen, egui::Key::Escape);
    assert!(screen.query_by_label("g-ok: Finished").is_none());
    assert!(
        open_trial_of(&screen).is_some(),
        "Escape closed the rows only"
    );

    screen.get_by_label("Show groups").click();
    screen.run_steps(2);
    let blank = egui::pos2(900.0, 560.0);
    screen.event(egui::Event::PointerMoved(blank));
    for pressed in [true, false] {
        screen.event(egui::Event::PointerButton {
            pos: blank,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        screen.run_steps(2);
    }
    assert!(
        screen.query_by_label("g-ok: Finished").is_none(),
        "a press outside the rows closed them"
    );
    assert!(
        open_trial_of(&screen).is_some(),
        "the press outside closed the rows only"
    );

    screen.get_by_label("Show groups").click();
    screen.run_steps(2);
    screen.get_by_label("g-ok: Finished").click();
    screen.run_steps(2);
    assert_eq!(
        open_trial_of(&screen),
        None,
        "the group's page replaces the trial"
    );
    assert!(screen.query_by_label("Hide groups").is_none());
    screen.get_by_label("g-ok: Finished");
}

// Given: groups beside an opened trial, shrunk to a rail
// When: the dot of the open group is pressed
// Then: the group's page replaces the trial and the groups are a column again
#[test]
fn a_dot_of_the_rail_opens_its_group() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDE,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    screen.get_by_label("Open g-ok: Finished").click();
    screen.run_steps(2);
    assert_eq!(open_trial_of(&screen), None);
    assert!(evaluation(&screen).member.is_none());
    screen.get_by_label("g-ok: Finished");
}

// Given: a member whose replay is unusable
// When: its Trials tab is drawn
// Then: "Replay: unusable" ends the tab, after the cards
#[test]
fn an_unusable_replay_is_said_at_the_end_of_the_trials_tab() {
    let phase = EvaluationMemberPhase::Finished;
    let mut member = counted(phase, 2, 0);
    member.replay.presence = ArtifactPresence::Problem;
    let mut screen = open_group(
        polling(),
        detail(EvaluationGroupPhase::Finished, vec![member.clone()]),
        &[],
    );
    screen.get_by_label("thr-b: Finished").click();
    let acts = asked(&mut screen);
    let (tag, list) = pick_list(&acts).expect("the trials are read");
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::Trials(ready(
            &list.operation_id,
            EvaluationMemberTrials {
                member,
                trials: two_cards(),
                trials_omitted: 0,
                trials_unlisted: 0,
            },
        ))))),
    );
    assert!(screen.query_by_label("Replay: unusable").is_none());
    open_trials_tab(&mut screen);
    let replay = screen.get_by_label("Replay: unusable").rect();
    let last = screen.get_by_label("baseline #2: Completed").rect();
    assert!(replay.min.y > last.max.y);
}

// ---- a member opened from another pane (the Subagents band's links) ----------------------------

/// The reads of `m-a` that were left waiting.
struct Left {
    report: (u64, GetEvaluationReport),
    list: (u64, ListEvaluationTrials),
    summary: (u64, GetEvaluationTrial),
    transcript: (u64, GetEvaluationTranscript),
}

/// `m-a` of `g-ok`, which runs, on its Trials tab with its finished baseline #1 open in the
/// panel, and every read it made left unanswered (the cards are read again at once, as the
/// feature polls with no wait).
fn running_member_with_a_trial_open() -> (Harness<'static, Screen>, Left) {
    let phase = EvaluationMemberPhase::RunningTrials;
    let mut screen = open_group_on(
        polling(),
        detail(
            EvaluationGroupPhase::Running,
            vec![member_in("m-a", 0, "thr-b", phase)],
        ),
        &[],
        WIDE,
    );
    screen
        .get_by_label(&format!("thr-b: {}", member_phase_label(phase)))
        .click();
    let acts = asked(&mut screen);
    let report = pick_report(&acts).expect("the report is read");
    let (tag, list) = pick_list(&acts).expect("the trials are read");
    answer(
        &mut screen,
        tag,
        trials_reply(
            &list.operation_id,
            phase,
            vec![
                finished("baseline", 1, "completed", 5_000),
                card("baseline", 2, "running", Some(10)),
            ],
        ),
    );
    open_trials_tab(&mut screen);
    screen.get_by_label("baseline #1: Completed").click();
    let acts = asked(&mut screen);
    let left = Left {
        report,
        list: pick_list(&acts).expect("the cards are read again"),
        summary: pick_summary(&acts).expect("the summary"),
        transcript: pick_transcript(&acts).expect("the conversation"),
    };
    screen.get_by_label("Close trial");
    (screen, left)
}

fn open_member(screen: &mut Harness<'static, Screen>, group: &str, member: &str, tab: MemberTab) {
    screen
        .state_mut()
        .feature
        .as_evaluation_mut()
        .unwrap()
        .open_member(
            group_id(group),
            EvaluationMemberId::new(member).unwrap(),
            tab,
        );
}

/// [`running_member_with_a_trial_open`], then `m-b` of the same group opened on its Trials tab:
/// the reads it asks for (its cards and its report) are the second and third returned.
fn left_for_another_member() -> (Harness<'static, Screen>, Left, (u64, ListEvaluationTrials)) {
    let (mut screen, left) = running_member_with_a_trial_open();
    open_member(&mut screen, "g-ok", "m-b", MemberTab::Trials);
    let acts = asked(&mut screen);
    assert!(
        screen.query_by_label("baseline #1: Completed").is_none(),
        "m-a's cards are gone"
    );
    assert!(
        screen.query_by_label("Close trial").is_none(),
        "so is its panel"
    );
    screen.get_by_label("Loading trials…");
    assert!(evaluation(&screen).report.is_none());
    let (tag, list) = pick_list(&acts).expect("m-b's cards are read");
    assert_eq!(list.member.as_str(), "m-b");
    let report = pick_report(&acts).expect("m-b's report is read");
    assert_eq!(report.1.member.as_str(), "m-b");
    (screen, left, (tag, list))
}

// Given: m-a's reads out (its report, cards, summary and conversation) while its trial is open,
//        and m-b of the same group opened from another pane; m-b's cards fail to read
// When: m-a's reads answer, for the first time, with data
// Then: m-b's failure stays and none of m-a is shown or kept
#[test]
fn a_member_opened_from_another_pane_does_not_show_the_answers_of_the_one_left() {
    let (mut screen, left, b_list) = left_for_another_member();
    answer(&mut screen, b_list.0, read_failed());
    screen.get_by_label_contains("the core could not read it");

    answer(
        &mut screen,
        left.report.0,
        report_answer(&left.report.1.operation_id, "the report of m-a"),
    );
    answer(
        &mut screen,
        left.list.0,
        trials_reply(
            &left.list.1.operation_id,
            EvaluationMemberPhase::RunningTrials,
            vec![finished("baseline", 1, "completed", 5_000)],
        ),
    );
    answer(
        &mut screen,
        left.summary.0,
        summary_reply(&left.summary.1.operation_id, true),
    );
    answer(
        &mut screen,
        left.transcript.0,
        page_reply(
            &left.transcript.1.operation_id,
            vec![entry(1, "user", "from m-a")],
            "c1",
            false,
        ),
    );
    screen.get_by_label_contains("the core could not read it");
    assert!(screen.query_by_label("baseline #1: Completed").is_none());
    assert!(screen.query_by_label("Close trial").is_none());
    assert!(evaluation(&screen).report.is_none());
    assert!(evaluation(&screen).trials.list.is_none());
    assert!(asked(&mut screen).is_empty());
}

// Given: the same, with m-b's cards read
// When: m-a's reads fail, for the first time
// Then: no failure is shown, nothing more is asked, and m-b's card stays
#[test]
fn a_failure_for_the_member_left_does_not_fail_the_one_opened_from_another_pane() {
    let (mut screen, left, b_list) = left_for_another_member();
    answer(
        &mut screen,
        b_list.0,
        trials_reply_of(
            &b_list.1.operation_id,
            "m-b",
            EvaluationMemberPhase::Finished,
            vec![finished("candidate", 1, "completed", 7_000)],
        ),
    );
    screen.get_by_label("candidate #1: Completed");
    assert!(asked(&mut screen).is_empty());

    for tag in [
        left.report.0,
        left.list.0,
        left.summary.0,
        left.transcript.0,
    ] {
        answer(&mut screen, tag, read_failed());
    }
    assert!(
        screen
            .query_by_label_contains("the core could not read it")
            .is_none()
    );
    screen.get_by_label("candidate #1: Completed");
    assert!(asked(&mut screen).is_empty());
}

// Given: a finished member's trial open in the panel, on its Trials tab
// When: the same member is opened on its Report from another pane
// Then: nothing is read; the Report tab is in front and the panel is closed
#[test]
fn opening_the_member_already_shown_reads_nothing_and_closes_its_trial() {
    let mut screen = member_screen_on(
        polling(),
        EvaluationMemberPhase::Finished,
        two_cards(),
        WIDE,
    );
    screen.get_by_label("baseline #1: Completed").click();
    asked(&mut screen);
    assert!(open_trial_of(&screen).is_some());
    assert_eq!(evaluation(&screen).member_tab, MemberTab::Trials);

    open_member(&mut screen, "g-ok", "m-a", MemberTab::Report);
    let acts = asked(&mut screen);
    assert!(acts.is_empty(), "{acts:?}");
    assert_eq!(evaluation(&screen).member_tab, MemberTab::Report);
    assert_eq!(open_trial_of(&screen), None);
    assert!(screen.query_by_label("Close trial").is_none());
}

// Given: m-a of g-ok shown with reads out
// When: m-x of another group, g-2, is opened from another pane
// Then: the group, the report and the cards of m-x are each read once, and nothing for g-ok;
//       what g-ok's reads answer later is dropped
#[test]
fn a_member_of_another_group_is_read_once_and_the_old_answers_are_dropped() {
    let (mut screen, left) = running_member_with_a_trial_open();
    open_member(&mut screen, "g-2", "m-x", MemberTab::Report);
    let acts = asked(&mut screen);
    assert_eq!(acts.len(), 3, "{acts:?}");
    let group = gets(&acts);
    assert_eq!(group.len(), 1);
    assert_eq!(group[0].1.group.as_str(), "g-2");
    let (_, report) = pick_report(&acts).expect("m-x's report");
    assert_eq!(
        (report.group.as_str(), report.member.as_str()),
        ("g-2", "m-x")
    );
    let (_, list) = pick_list(&acts).expect("m-x's cards");
    assert_eq!((list.group.as_str(), list.member.as_str()), ("g-2", "m-x"));

    answer(
        &mut screen,
        left.report.0,
        report_answer(&left.report.1.operation_id, "the report of m-a"),
    );
    answer(
        &mut screen,
        left.list.0,
        trials_reply(
            &left.list.1.operation_id,
            EvaluationMemberPhase::RunningTrials,
            vec![finished("baseline", 1, "completed", 5_000)],
        ),
    );
    assert!(evaluation(&screen).report.is_none());
    assert!(evaluation(&screen).trials.list.is_none());
    assert_eq!(open_trial_of(&screen), None);
    assert!(asked(&mut screen).is_empty());
}
