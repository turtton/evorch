//! Stop, Continue, a question's answer and a tool approval: each shows that it was pressed in
//! the frame of the click, keeps its size, and says what came of it. Nothing is sent twice.
use std::time::Duration;

use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;
use web_time::Instant;
use workbench_protocol::commands::{ApprovalDecision, Command, CommandReply};
use workbench_protocol::envelope::{ReplyPayload, ReplyResult, RequestBody};
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::{ApprovalId, RunId};
use workbench_protocol::namespaces::{
    ApprovalsCommand, ApprovalsEvent, ConversationCommand, ExecutionCommand, ExecutionEvent,
    ExecutionQuery, ExecutionReply, QuestionsCommand,
};
use workbench_protocol::queries::{Query, QueryReply};
use workbench_protocol::views::ApprovalState;
use workbench_protocol::wire::Revision;

use super::super::click_ops::{Kind, Target};
use super::super::connection::click_support::{
    Answer, apply, deliver, deliver_behind, deliver_read, read_refused,
};
use super::*;

const REASON: &str = "the target is busy";
/// A window so tall that all of the conversation fits, so a new line cannot scroll it.
const TALL: f32 = 2400.0;

/// The thread's run is `phase`, and the input of its approval was read, so both decisions are
/// offered.
fn open(phase: RunPhase) -> Screen {
    open_sized(phase, 900.0)
}

fn open_sized(phase: RunPhase, height: f32) -> Screen {
    let mut screen = screen_from(
        egui::vec2(1440.0, height),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.runs.get_mut("run-1").unwrap().phase = phase;
            shared
                .cache
                .approval_inputs
                .insert("ap-1".into(), "cargo test -p auth".into());
        },
    );
    screen.settle();
    screen.harness.run_steps(8);
    commands(&mut screen);
    screen
}

fn commands(screen: &mut Screen) -> Vec<Command> {
    let mut commands = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Command { command, .. } = action {
            commands.push(command);
        }
    }
    commands
}

fn pointer(screen: &mut Screen, at: egui::Pos2, pressed: bool) {
    screen.harness.event(egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(1);
}

/// Clicks the button named `label` and stops at the frame that took the release.
fn click(screen: &mut Screen, label: &str) {
    let at = rect(screen, label).center();
    screen.harness.event(egui::Event::PointerMoved(at));
    screen.harness.run_steps(1);
    pointer(screen, at, true);
    pointer(screen, at, false);
}

fn rect(screen: &Screen, label: &str) -> egui::Rect {
    screen.harness.get_by_label(label).rect()
}

fn enabled(screen: &Screen, label: &str) -> bool {
    !screen
        .harness
        .get_by_label(label)
        .accesskit_node()
        .is_disabled()
}

fn shows(screen: &Screen, part: &str) -> bool {
    screen
        .harness
        .query_all_by_label_contains(part)
        .next()
        .is_some()
}

/// The one command the click sent.
fn sent(screen: &mut Screen) -> Command {
    let mut sent = commands(screen);
    assert_eq!(sent.len(), 1, "one command for one click: {sent:?}");
    sent.remove(0)
}

fn answer(screen: &mut Screen, command: Command, answer: Answer) {
    deliver(&screen.shared, &screen.harness.ctx, command, answer);
    screen.harness.run_steps(8);
}

/// A new cut was installed: the state was read again.
fn read_again(screen: &mut Screen) {
    screen.shared.lock().unwrap().projection += 1;
    screen.harness.run_steps(8);
}

fn set_phase(screen: &mut Screen, phase: RunPhase) {
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .get_mut("run-1")
        .unwrap()
        .phase = phase;
    screen.harness.run_steps(8);
}

/// Clicks `label` and checks what every button must do in that frame: a spinner named
/// `progress` inside it, the button off, at exactly the same place and size. Returns the
/// command and the place.
fn press(screen: &mut Screen, label: &str, progress: &str) -> (Command, egui::Rect) {
    let idle = rect(screen, label);
    assert!(enabled(screen, label));
    assert!(!shows(screen, progress));
    click(screen, label);
    let spinner = rect(screen, progress);
    assert_eq!(rect(screen, label), idle, "the button does not change size");
    assert!(idle.contains_rect(spinner), "{spinner:?} in {idle:?}");
    assert!(!enabled(screen, label));
    let command = sent(screen);
    screen.harness.run_steps(8);
    assert_eq!(rect(screen, label), idle);
    (command, idle)
}

fn refused_then_pressable(
    screen: &Screen,
    (label, progress, line): (&str, &str, &str),
    idle: egui::Rect,
) {
    assert!(
        painted(screen, line) && shows(screen, REASON),
        "why it was refused is on screen"
    );
    assert!(!shows(screen, progress));
    assert!(enabled(screen, label));
    assert_eq!(rect(screen, label).size(), idle.size());
}

// Given: a running conversation
// When: Stop is clicked, and the core refuses it
// Then: the click's frame shows the same button waiting, then why nothing was stopped
#[test]
fn a_refused_stop_says_why_and_can_be_pressed_again() {
    let mut screen = open(RunPhase::Running);
    let (command, idle) = press(&mut screen, "Stop", "Stopping…");
    assert!(matches!(
        command,
        Command::Execution(ExecutionCommand::StopChat(_))
    ));
    uncover(&mut screen);
    screen.capture("stop-pending");

    answer(&mut screen, command, Answer::Refuse(REASON));

    refused_then_pressable(&screen, ("Stop", "Stopping…", "Not stopped: "), idle);
    uncover(&mut screen);
    screen.capture("stop-refused");
    assert!(commands(&mut screen).is_empty());
}

// Given: a Stop whose reply was lost
// When: Escape is pressed, and then the state is read again with the run still running
// Then: nothing is sent again, the line says it is unconfirmed, and then that it did not happen
#[test]
fn a_lost_stop_stays_waiting_until_the_state_is_read_again() {
    let mut screen = open(RunPhase::Running);
    let (command, idle) = press(&mut screen, "Stop", "Stopping…");

    answer(&mut screen, command, Answer::Lose);

    screen
        .harness
        .get_by_label("Stop unconfirmed… Reading the latest state.");
    screen.harness.get_by_label("Stopping…");
    assert_eq!(rect(&screen, "Stop"), idle);
    uncover(&mut screen);
    assert!(painted(&screen, "Stop unconfirmed"));
    screen.capture("stop-unconfirmed");
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(4);
    assert!(commands(&mut screen).is_empty(), "nothing is sent again");

    read_again(&mut screen);

    screen
        .harness
        .get_by_label("Stop not confirmed: the run is still running");
    assert!(painted(&screen, "Stop not confirmed"));
    assert!(enabled(&screen, "Stop"));
    assert!(!shows(&screen, "Stopping…"));
    assert!(commands(&mut screen).is_empty());
}

// Given: a Stop the core took
// When: the run is still running, and then is cancelled
// Then: the button waits for the state, then is the Continue of the same size
#[test]
fn an_accepted_stop_waits_for_the_state() {
    let mut screen = open(RunPhase::Running);
    let (command, idle) = press(&mut screen, "Stop", "Stopping…");

    answer(&mut screen, command, Answer::Accept);
    screen.harness.get_by_label("Stopping…");

    set_phase(&mut screen, RunPhase::Cancelled);

    assert!(!shows(&screen, "Stopping…"));
    assert!(!shows(&screen, "Stop unconfirmed"));
    assert_eq!(rect(&screen, "Continue"), idle);
}

// Given: a stopped conversation
// When: Continue is clicked and the core refuses it
// Then: the button waits in the click's frame, then the header says why
#[test]
fn a_refused_continue_says_why_and_can_be_pressed_again() {
    let mut screen = open(RunPhase::Cancelled);
    let (command, idle) = press(&mut screen, "Continue", "Continuing…");
    uncover(&mut screen);
    screen.capture("continue-pending");
    assert!(matches!(
        command,
        Command::Conversation(ConversationCommand::ContinueChat(_))
    ));

    answer(&mut screen, command, Answer::Refuse(REASON));

    let line = "Last Continue was refused: ";
    refused_then_pressable(&screen, ("Continue", "Continuing…", line), idle);
    assert!(commands(&mut screen).is_empty());
}

#[test]
fn a_lost_continue_stays_waiting_until_the_state_is_read_again() {
    let mut screen = open(RunPhase::Cancelled);
    let (command, idle) = press(&mut screen, "Continue", "Continuing…");
    uncover(&mut screen);
    screen.capture("continue-pending");

    answer(&mut screen, command, Answer::Lose);

    screen
        .harness
        .get_by_label("Continue unconfirmed… Reading the latest state.");
    screen.harness.get_by_label("Continuing…");
    assert_eq!(rect(&screen, "Continue"), idle);
    read_again(&mut screen);
    screen
        .harness
        .get_by_label("Continue not confirmed: the run is still stopped");
    assert!(painted(&screen, "Continue not confirmed"));
    assert!(enabled(&screen, "Continue"));
    assert!(commands(&mut screen).is_empty());
}

/// The conversation's question with `/home` picked as its answer.
fn answering() -> Screen {
    let mut screen = open(RunPhase::WaitingForUser);
    screen.harness.get_by_label("/home").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Send answer").scroll_to_me();
    screen.harness.run_steps(4);
    screen
}

#[test]
fn a_refused_answer_says_why_and_can_be_sent_again() {
    let mut screen = answering();
    let (command, idle) = press(&mut screen, "Send answer", "Sending answer…");
    assert!(matches!(
        command,
        Command::Questions(QuestionsCommand::AnswerUserQuestionGroup(_))
    ));
    uncover(&mut screen);
    screen.capture("answer-pending");

    answer(&mut screen, command, Answer::Refuse(REASON));

    uncover(&mut screen);
    screen.capture("answer-refused");
    let line = "Answer not sent: ";
    refused_then_pressable(&screen, ("Send answer", "Sending answer…", line), idle);
    assert!(commands(&mut screen).is_empty());
}

#[test]
fn a_lost_answer_stays_waiting_until_the_state_is_read_again() {
    let mut screen = answering();
    let (command, idle) = press(&mut screen, "Send answer", "Sending answer…");

    answer(&mut screen, command, Answer::Lose);

    screen
        .harness
        .get_by_label("Answer unconfirmed… Reading the latest state.");
    screen.harness.get_by_label("Sending answer…");
    uncover(&mut screen);
    assert!(painted(&screen, "Answer unconfirmed"));
    screen.capture("answer-unconfirmed");
    screen.harness.get_by_label("Sending answer…");
    assert_eq!(rect(&screen, "Send answer").size(), idle.size());
    assert!(!enabled(&screen, "Send answer"));
    read_again(&mut screen);
    screen
        .harness
        .get_by_label("Answer not confirmed: the question is still open");
    assert!(painted(&screen, "Answer not confirmed"));
    assert!(enabled(&screen, "Send answer"));
    assert!(commands(&mut screen).is_empty());
}

fn decision(command: &Command) -> ApprovalDecision {
    let Command::Approvals(ApprovalsCommand::DecideToolApproval(decide)) = command else {
        panic!("a decision was expected: {command:?}");
    };
    decide.decision
}

// Given: a tool approval
// When: one of the two decisions is clicked and the core refuses it
// Then: that button waits and the other is off, both keep their size, then why is said
#[test]
fn a_refused_decision_says_why_and_offers_both_again() {
    for (label, other, progress, line, expected) in [
        (
            "Approve",
            "Reject",
            "Approving…",
            "Not approved: ",
            ApprovalDecision::Approve,
        ),
        (
            "Reject",
            "Approve",
            "Rejecting…",
            "Not rejected: ",
            ApprovalDecision::Deny,
        ),
    ] {
        let mut screen = open(RunPhase::WaitingForApproval);
        let sibling = rect(&screen, other);
        let (command, idle) = press(&mut screen, label, progress);
        assert_eq!(decision(&command), expected);
        assert!(!enabled(&screen, other), "the other waits with it");
        assert_eq!(rect(&screen, other), sibling);
        uncover(&mut screen);
        screen.capture(&format!("{}-pending", label.to_lowercase()));

        answer(&mut screen, command, Answer::Refuse(REASON));

        uncover(&mut screen);
        screen.capture(&format!("{}-refused", label.to_lowercase()));
        refused_then_pressable(&screen, (label, progress, line), idle);
        assert!(enabled(&screen, other));
        assert_eq!(rect(&screen, other).size(), sibling.size());
        assert!(commands(&mut screen).is_empty());
    }
}

#[test]
fn a_lost_decision_stays_waiting_until_the_state_is_read_again() {
    let mut screen = open(RunPhase::WaitingForApproval);
    let (command, idle) = press(&mut screen, "Approve", "Approving…");

    answer(&mut screen, command, Answer::Lose);

    screen
        .harness
        .get_by_label("Approval unconfirmed… Reading the latest state.");
    screen.harness.get_by_label("Approving…");
    assert_eq!(rect(&screen, "Approve").size(), idle.size());
    assert!(!enabled(&screen, "Reject"));
    uncover(&mut screen);
    assert!(painted(&screen, "Approval unconfirmed"));
    screen.capture("approve-unconfirmed");
    read_again(&mut screen);
    screen
        .harness
        .get_by_label("Approval not confirmed: the request is still pending");
    assert!(painted(&screen, "Approval not confirmed"));
    assert!(enabled(&screen, "Approve"));
    assert!(enabled(&screen, "Reject"));
    assert!(commands(&mut screen).is_empty());
}

// Given: a Stop queued when the connection is lost
// When: the connection refuses what it never sent
// Then: the button is offered again and says it did not leave
#[test]
fn a_press_the_connection_never_sent_says_so() {
    let mut screen = open(RunPhase::Running);
    let idle = rect(&screen, "Stop");
    click(&mut screen, "Stop");
    let action = std::iter::from_fn(|| screen.actions.try_recv().ok())
        .find(|action| matches!(action, Action::Command { .. }))
        .expect("the Stop was queued");

    super::super::connection::refuse_while_disconnected(
        &screen.shared,
        &screen.harness.ctx,
        action,
    );
    screen.harness.run_steps(8);

    screen
        .harness
        .get_by_label("Not stopped: the request was not sent");
    assert!(enabled(&screen, "Stop"));
    assert_eq!(rect(&screen, "Stop"), idle);
    assert!(commands(&mut screen).is_empty());
}

// Given: a Stop still waiting
// When: the person moves to another conversation and back
// Then: it still waits, and nothing was sent again
#[test]
fn a_waiting_press_is_kept_across_the_selection() {
    let mut screen = open(RunPhase::Running);
    let (_, idle) = press(&mut screen, "Stop", "Stopping…");

    screen.shared.lock().unwrap().selected_thread = Some(ThreadId::new("thr-7").unwrap());
    screen.harness.run_steps(8);
    screen.shared.lock().unwrap().selected_thread = Some(ThreadId::new("thr-1").unwrap());
    screen.harness.run_steps(8);

    screen.harness.get_by_label("Stopping…");
    assert_eq!(rect(&screen, "Stop"), idle);
    assert!(commands(&mut screen).is_empty());
}

/// A screen on which a new line moves nothing around the button:
/// all of the conversation fits, and the question card has a height the person gave it, so the
/// panel above the composer does not grow. A change of the button's place is then its own.
fn fixed(phase: RunPhase) -> Screen {
    let mut screen = open_sized(phase, TALL);
    if phase == RunPhase::WaitingForUser {
        screen.harness.get_by_label("/home").click();
        screen.harness.run_steps(4);
        let edge = rect(&screen, "Question card height").center();
        let taller = edge - egui::vec2(0.0, 150.0);
        screen.harness.hover_at(edge);
        screen.harness.run_steps(2);
        screen.harness.drag_at(edge);
        screen.harness.run_steps(2);
        screen.harness.hover_at(taller);
        screen.harness.run_steps(2);
        screen.harness.drop_at(taller);
        screen.harness.run_steps(8);
    }
    screen
}

// Given: a layout in which the parent of the button stays where it is when a line appears
// When: a press is refused, or its reply is lost and the state is then read again
// Then: the line is shown, and the button is exactly where it was before the press
#[test]
fn a_resolved_press_leaves_the_button_where_it_was() {
    use RunPhase::{Cancelled, Running, WaitingForApproval, WaitingForUser};
    for (phase, label, progress, not_confirmed) in [
        (Running, "Stop", "Stopping…", "Stop not confirmed"),
        (
            Cancelled,
            "Continue",
            "Continuing…",
            "Continue not confirmed",
        ),
        (
            WaitingForUser,
            "Send answer",
            "Sending answer…",
            "Answer not confirmed",
        ),
        (
            WaitingForApproval,
            "Approve",
            "Approving…",
            "Approval not confirmed",
        ),
        (
            WaitingForApproval,
            "Reject",
            "Rejecting…",
            "Rejection not confirmed",
        ),
    ] {
        let mut screen = fixed(phase);
        let (command, idle) = press(&mut screen, label, progress);
        answer(&mut screen, command, Answer::Refuse(REASON));
        assert!(shows(&screen, REASON), "{label}");
        assert!(enabled(&screen, label), "{label}");
        assert_eq!(rect(&screen, label), idle, "{label} refused");

        let mut screen = fixed(phase);
        let (command, idle) = press(&mut screen, label, progress);
        answer(&mut screen, command, Answer::Lose);
        assert!(shows(&screen, "unconfirmed"), "{label}");
        assert_eq!(rect(&screen, label), idle, "{label} unconfirmed");
        read_again(&mut screen);
        assert!(shows(&screen, not_confirmed), "{label}");
        assert!(enabled(&screen, label), "{label}");
        assert_eq!(rect(&screen, label), idle, "{label} read again");
    }
}

/// Takes the pointer off the button, so that a capture shows what is inside it.
fn uncover(screen: &mut Screen) {
    screen
        .harness
        .event(egui::Event::PointerMoved(egui::Pos2::ZERO));
    screen.harness.run_steps(2);
}

/// Whether `text` is painted whole: a label can be in the tree while a scroll area cuts it off.
fn painted(screen: &Screen, text: &str) -> bool {
    fn within(shape: &egui::Shape, clip: egui::Rect, text: &str) -> bool {
        match shape {
            egui::Shape::Text(shape) => {
                shape.galley.text().contains(text)
                    && clip.contains_rect(shape.visual_bounding_rect())
            }
            egui::Shape::Vec(shapes) => shapes.iter().any(|shape| within(shape, clip, text)),
            _ => false,
        }
    }
    screen
        .harness
        .output()
        .shapes
        .iter()
        .any(|shape| within(&shape.shape, shape.clip_rect, text))
}

fn run_changed(screen: &Screen, phase: RunPhase, revision: u64) -> UiEvent {
    let mut run = screen.shared.lock().unwrap().cache.runs["run-1"].clone();
    run.phase = phase;
    run.revision = Revision(revision);
    UiEvent::Execution(ExecutionEvent::RunChanged { run })
}

/// The reads of a pressed button's run that the window queued; it queued no command.
fn reads(screen: &mut Screen) -> Vec<Action> {
    let mut reads = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        match action {
            Action::Command { command, .. } => panic!("nothing is sent again: {command:?}"),
            Action::ReadClickTarget(_) => reads.push(action),
            _ => {}
        }
    }
    reads
}

/// Draws the frames that are judged at `instant`.
fn judge_at(screen: &mut Screen, instant: Instant) {
    screen.harness.state_mut().clock_at = Some(instant);
    screen.harness.run_steps(8);
}

/// Past the deadline of a press that was answered before this is asked.
fn overdue() -> Instant {
    Instant::now() + Duration::from_secs(31)
}

/// Answers the one queued read with the run in `phase`, and checks which run was asked for.
fn answer_read(screen: &mut Screen, mut queued: Vec<Action>, run: &str, phase: &str) {
    assert_eq!(queued.len(), 1, "one read");
    let detail = view(json!({
        "summary": {"id": run, "thread": "thr-1", "role": "worker", "phase": phase,
            "revision": "4"},
        "name": "Agent", "lifecycle": "terminal", "source": "history_only",
        "child_count": 0, "revision": "4",
    }));
    let asked = deliver_read(
        &screen.shared,
        &screen.harness.ctx,
        queued.remove(0),
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Execution(
            ExecutionReply::Run(detail),
        ))),
    );
    let RequestBody::Query(Query::Execution(ExecutionQuery::GetRun(target))) = asked else {
        panic!("a run read was expected: {asked:?}");
    };
    assert_eq!(
        (target.thread.as_str(), target.run.as_str()),
        ("thr-1", run)
    );
    screen.harness.run_steps(8);
}

/// The button is offered again, with no line saying that something did or did not happen.
fn offered_again(screen: &Screen, label: &str, progress: &str) {
    assert!(!shows(screen, progress));
    assert!(enabled(screen, label));
    for line in [
        "not confirmed",
        "unconfirmed",
        "Not stopped",
        "Not continued",
    ] {
        assert!(!shows(screen, line), "{line}");
    }
}

// Given: a Stop whose run stops and runs again in events that are applied together
// When: the reply comes before those events, or after them
// Then: the press is settled by what the events showed, and Stop can be pressed again
#[test]
fn a_stop_that_was_undone_within_one_batch_of_events_is_settled() {
    for reply_first in [true, false] {
        let mut screen = open(RunPhase::Running);
        let (command, _) = press(&mut screen, "Stop", "Stopping…");
        let events = vec![
            run_changed(&screen, RunPhase::Cancelled, 5),
            run_changed(&screen, RunPhase::Running, 6),
        ];
        if reply_first {
            answer(&mut screen, command, Answer::Accept);
            screen.harness.get_by_label("Stopping…");
            apply(&screen.shared, events);
        } else {
            deliver_behind(&screen.shared, &screen.harness.ctx, command, events);
        }
        screen.harness.run_steps(8);

        offered_again(&screen, "Stop", "Stopping…");
        assert!(reads(&mut screen).is_empty(), "reply first: {reply_first}");
    }
}

// Given: an accepted Stop whose run ends up as it was, so no event says anything
// When: the time the press waits for the state has passed
// Then: the run is read once, and Stop is offered again without saying it stopped or did not
#[test]
fn a_stop_that_no_event_settles_is_settled_by_one_read_of_its_run() {
    let mut screen = open(RunPhase::Running);
    let pressed = Instant::now();
    let (command, _) = press(&mut screen, "Stop", "Stopping…");
    answer(&mut screen, command, Answer::Accept);

    judge_at(&mut screen, pressed + Duration::from_secs(29));
    screen.harness.get_by_label("Stopping…");
    assert!(reads(&mut screen).is_empty());

    judge_at(&mut screen, overdue());
    let queued = reads(&mut screen);
    answer_read(&mut screen, queued, "run-1", "running");

    offered_again(&screen, "Stop", "Stopping…");
    assert!(reads(&mut screen).is_empty());
}

// Given: a Stop that is due to be read while the queue to the core is full
// When: the queue has room again, and the read then fails
// Then: the read leaves exactly once, and nothing else is sent
#[test]
fn a_read_that_found_the_queue_full_leaves_once_when_there_is_room() {
    let mut screen = open(RunPhase::Running);
    let (command, _) = press(&mut screen, "Stop", "Stopping…");
    answer(&mut screen, command, Answer::Accept);
    let queue = screen.harness.state().actions.clone();
    while queue.try_send(Action::Shutdown).is_ok() {}

    judge_at(&mut screen, overdue());
    assert!(reads(&mut screen).is_empty(), "nothing fitted");

    screen.harness.run_steps(8);
    let mut queued = reads(&mut screen);
    assert_eq!(queued.len(), 1);
    deliver_read(
        &screen.shared,
        &screen.harness.ctx,
        queued.remove(0),
        read_refused(),
    );
    screen.harness.run_steps(8);

    screen.harness.get_by_label("Stopping…");
    assert!(reads(&mut screen).is_empty(), "there is no second read");
}

// Given: an accepted Stop, and a later continue by another client that put the run back as it was
// When: the one read finds the run not active while the screen still has it active
// Then: the press is settled, and what is on screen is left to the events
#[test]
fn a_read_that_finds_the_run_stopped_settles_the_stop_and_changes_nothing_else() {
    let mut screen = open(RunPhase::Running);
    let (command, _) = press(&mut screen, "Stop", "Stopping…");
    answer(&mut screen, command, Answer::Accept);

    judge_at(&mut screen, overdue());
    let queued = reads(&mut screen);
    answer_read(&mut screen, queued, "run-1", "cancelled");

    offered_again(&screen, "Stop", "Stopping…");
    assert_eq!(
        screen.shared.lock().unwrap().cache.runs["run-1"].phase,
        RunPhase::Running
    );
    assert!(reads(&mut screen).is_empty());
}

// Given: an accepted Continue whose root ends up as it was, so no event says anything
// When: the time the press waits has passed
// Then: the run the reply named is read once and Continue is offered again; a reply that names
//       no run is read for nothing
#[test]
fn a_continue_that_no_event_settles_is_settled_by_one_read_of_the_run_it_named() {
    let mut screen = open(RunPhase::Cancelled);
    let pressed = Instant::now();
    let (command, _) = press(&mut screen, "Continue", "Continuing…");
    let mut reply = CommandReply::accepted();
    reply.run_id = Some(RunId::new("run-9").unwrap());
    answer(&mut screen, command, Answer::With(Box::new(reply)));

    judge_at(&mut screen, pressed + Duration::from_secs(29));
    screen.harness.get_by_label("Continuing…");
    assert!(reads(&mut screen).is_empty());

    judge_at(&mut screen, overdue());
    let queued = reads(&mut screen);
    answer_read(&mut screen, queued, "run-9", "done");

    offered_again(&screen, "Continue", "Continuing…");
    assert!(reads(&mut screen).is_empty());

    let mut screen = open(RunPhase::Cancelled);
    let (command, _) = press(&mut screen, "Continue", "Continuing…");
    answer(&mut screen, command, Answer::Accept);
    judge_at(&mut screen, overdue());
    screen.harness.get_by_label("Continuing…");
    assert!(reads(&mut screen).is_empty());
}

fn approval_1() -> Target {
    Target::Approval(ApprovalId::new("ap-1").unwrap())
}

fn approval_state(screen: &Screen) -> ApprovalState {
    screen.shared.lock().unwrap().cache.approvals["ap-1"].state
}

/// The press is over and nothing says that the decision did or did not happen.
fn decision_settled(screen: &Screen) {
    {
        let shared = screen.shared.lock().unwrap();
        assert_eq!(shared.clicks.pending(&approval_1()), None);
        assert_eq!(shared.clicks.note(&approval_1()), None);
    }
    for line in [
        "not confirmed",
        "unconfirmed",
        "Not approved",
        "Not rejected",
    ] {
        assert!(!shows(screen, line), "{line}");
    }
}

// Given: a tool approval
// When: a decision is accepted, with its event after the reply or before it
// Then: the press waits for the event and settles by it; nothing is read or sent again
#[test]
fn an_accepted_decision_waits_for_its_event_and_is_never_read() {
    for reply_first in [true, false] {
        for (label, progress, kind, decided) in [
            (
                "Approve",
                "Approving…",
                Kind::Approve,
                ApprovalState::Approved,
            ),
            ("Reject", "Rejecting…", Kind::Reject, ApprovalState::Denied),
        ] {
            let mut screen = open(RunPhase::WaitingForApproval);
            let (command, _) = press(&mut screen, label, progress);
            let mut approval = screen.shared.lock().unwrap().cache.approvals["ap-1"].clone();
            approval.state = decided;
            approval.revision = Revision(approval.revision.get() + 1);
            let events = vec![UiEvent::Approvals(ApprovalsEvent::ApprovalChanged {
                approval,
            })];
            if reply_first {
                answer(&mut screen, command, Answer::Accept);
                judge_at(&mut screen, overdue());
                assert_eq!(
                    screen.shared.lock().unwrap().clicks.pending(&approval_1()),
                    Some(kind)
                );
                assert_eq!(approval_state(&screen), ApprovalState::Pending);
                assert!(reads(&mut screen).is_empty());
                apply(&screen.shared, events);
            } else {
                deliver_behind(&screen.shared, &screen.harness.ctx, command, events);
            }
            screen.harness.run_steps(8);

            decision_settled(&screen);
            assert_eq!(approval_state(&screen), decided);
            assert!(reads(&mut screen).is_empty(), "reply first: {reply_first}");
        }
    }
}

// Given: a decision whose reply was lost
// When: the state is read again and no longer has that approval, as it is no longer pending
// Then: the press is over without saying what happened, and nothing is sent again
#[test]
fn a_lost_decision_whose_new_cut_has_no_such_approval_settles() {
    let mut screen = open(RunPhase::WaitingForApproval);
    let (command, _) = press(&mut screen, "Approve", "Approving…");
    answer(&mut screen, command, Answer::Lose);

    screen.shared.lock().unwrap().cache.approvals.remove("ap-1");
    read_again(&mut screen);

    decision_settled(&screen);
    assert!(commands(&mut screen).is_empty());
}
