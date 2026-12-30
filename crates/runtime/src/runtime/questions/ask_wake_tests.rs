//! What `ask_user` stores about the messages that woke a root, what a restart makes
//! incomplete, and what the wake record leaves alone.
use event_bus::{
    AgentMessage, AgentMessageKind, AgentRunPhase, EventKind, LifecycleEvent, ToolEvent,
};
use providers::ContentBlock;
use serde_json::{Value, json};
use storage::question_refs::{QuestionRefOrigin, QuestionRefTarget, WakeSummary};

use crate::mailbox::{CompletionNotice, QueuedMessage};
use crate::runtime::cancellation::HookPoint;
use crate::wake::harness::*;
use crate::{RunConfig, RunId, StopScope};

use QuestionRefOrigin::Wake;

const NOTHING: Option<WakeSummary> = None;

fn woke(runs: &[RunId]) -> Vec<(QuestionRefOrigin, QuestionRefTarget)> {
    runs.iter().map(|run| (Wake, run_target(*run))).collect()
}

fn missing_before_restart(total: u32) -> Option<WakeSummary> {
    Some(WakeSummary {
        omitted: 0,
        total,
        overflow: false,
        incomplete: true,
    })
}

fn delegate(background: bool) -> Value {
    json!({"target": {"role": "worker"}, "prompt": "report back", "background": background})
}

fn note(to: RunId, text: &str) -> Value {
    json!({"run_id": to.to_string(), "message": text})
}

/// A child of `turn`'s run sends it one message and finishes; the message is in the parent's
/// context when this returns.
async fn message_from_child(h: &mut Harness, turn: Turn) -> (Turn, RunId) {
    let parent = turn.run;
    turn.tool(&format!("delegate-{parent}"), "delegate", delegate(false));
    let child = h.child_turn(parent).await;
    let run = child.run;
    child.tool(
        &format!("send-{run}"),
        "send",
        note(parent, "a note from the child"),
    );
    h.turn(run).await.text("done");
    let turn = h.turn(parent).await;
    let (turn, _) = h.ok(turn, "inbox", json!({})).await;
    assert!(
        texts_holding(&turn.messages, "a note from the child") >= 1 || {
            let held = serde_json::to_string(&turn.messages).unwrap();
            held.contains("a note from the child")
        }
    );
    (turn, run)
}

async fn ask_and_read(h: &mut Harness, turn: Turn) -> (Turn, Stored) {
    let (turn, group) = h.ask(turn).await;
    let stored = h.stored(&group);
    (turn, stored)
}

// E2b: a message the parent's `wait` presented is a source, and two messages of one child are
// one source.
#[tokio::test]
async fn messages_a_wait_presents_are_one_source_per_sender() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    turn.tool("delegate", "delegate", delegate(true));
    let child = h.child_turn(lead).await;
    let run = child.run;
    let turn = h.turn(lead).await;
    h.events.drain_pending_snapshot();
    turn.tool("wait-1", "wait", json!({}));
    h.phase(lead, AgentRunPhase::Waiting).await;
    child.tool("send-1", "send", note(lead, "first note"));
    let turn = h.turn(lead).await;
    assert!(result_of(&turn.messages, "wait-1").1.contains("first note"));
    let child = h.turn(run).await;
    child.tool("send-2", "send", note(lead, "second note"));
    let child = h.turn(run).await;
    let (turn, _) = h.ok(turn, "inbox", json!({})).await;
    let (turn, stored) = ask_and_read(&mut h, turn).await;
    assert_eq!(stored.refs, woke(&[run]));
    assert_eq!(stored.counts(), (0, 1, false, false));
    drop((child, turn));
}

// E2b: an injected message is a source, whether it arrives during a turn or wakes the idle
// root.
#[tokio::test]
async fn injected_messages_are_sources() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    turn.tool("delegate-1", "delegate", delegate(true));
    let first = h.child_turn(lead).await;
    let turn = h.turn(lead).await;
    turn.tool("delegate-2", "delegate", delegate(true));
    let second = h.child_turn(lead).await;
    let turn = h.turn(lead).await;
    let (one, two) = (first.run, second.run);

    first.tool("send-1", "send", note(lead, "during the turn"));
    let first = h.turn(one).await;
    // The message reaches the context when the turn ends cleanly.
    turn.text("noted");
    let turn = h.turn(lead).await;
    assert_eq!(texts_holding(&turn.messages, "during the turn"), 1);
    let (turn, stored) = ask_and_read(&mut h, turn).await;
    assert_eq!(stored.refs, woke(&[one]));
    h.idle(turn).await;

    second.tool("send-2", "send", note(lead, "while idle"));
    let second = h.turn(two).await;
    let turn = h.turn(lead).await;
    let (turn, stored) = ask_and_read(&mut h, turn).await;
    assert_eq!(stored.refs, woke(&[two]));
    drop((first, second, turn));
}

// E2b: a `delegate` wait only signals that a message is waiting; the message is counted when
// it reaches the context.
#[tokio::test]
async fn a_delegate_signal_is_not_a_source_until_the_message_is_read() {
    let mut h = Harness::new();
    let (_lead, turn) = h.lead().await;
    let (turn, child) = message_from_child(&mut h, turn).await;
    let (turn, stored) = ask_and_read(&mut h, turn).await;
    assert_eq!(stored.refs, woke(&[child]));
    assert_eq!(stored.counts(), (0, 1, false, false));
    drop(turn);
}

// E2b: a result too large to present in full marks nothing as read; the message counts once,
// when it is injected.
#[tokio::test]
async fn a_message_behind_a_bounded_result_is_counted_once() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    turn.tool("delegate", "delegate", delegate(true));
    let mut child = h.child_turn(lead).await;
    let run = child.run;
    let turn = h.turn(lead).await;
    for n in 0..8 {
        child.tool(
            &format!("send-{n}"),
            "send",
            note(lead, &"long ".repeat(3000)),
        );
        child = h.turn(run).await;
    }
    let (turn, _) = h.ok(turn, "inbox", json!({})).await;
    let (turn, _) = h.ok(turn, "plan_read", json!({"view": "tree"})).await;
    let (turn, stored) = ask_and_read(&mut h, turn).await;
    assert_eq!(stored.refs, woke(&[run]));
    assert_eq!(stored.counts(), (0, 1, false, false));
    drop((child, turn));
}

// E2b: a child's question and completion notices are not sources.
#[tokio::test]
async fn question_and_completion_notices_are_not_sources() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    turn.tool("delegate", "delegate", delegate(true));
    let child = h.child_turn(lead).await;
    let run = child.run;
    let turn = h.turn(lead).await;
    child.tool("ask-child", "ask_user", ask_input(&[false]));
    h.turn(run).await.text("done");
    h.runtime.wait(run).await.unwrap();
    let (turn, _) = h.ok(turn, "plan_read", json!({"view": "tree"})).await;
    let shown = serde_json::to_string(&turn.messages).unwrap();
    assert!(shown.contains(&run.to_string()));
    let (turn, stored) = ask_and_read(&mut h, turn).await;
    assert_eq!((stored.refs, stored.summary), (vec![], NOTHING));
    drop(turn);
}

fn held(recipient: RunId, sender: RunId, text: &str) -> AgentMessage {
    AgentMessage {
        message_id: format!("held-{sender}"),
        sender_run_id: sender.to_string(),
        recipient_run_id: recipient.to_string(),
        kind: AgentMessageKind::Send,
        content: text.into(),
        reply_to: None,
    }
}

// E2b: a message held for a finished root counts once when the resumed run receives it.
#[tokio::test]
async fn a_held_message_is_a_source_when_it_is_released() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    turn.fail();
    h.runtime.wait(lead).await.unwrap();
    let sender = RunId::new(99);
    h.runtime.hold_queued_message(
        lead,
        QueuedMessage::explicit(held(lead, sender, "held note")),
    );
    h.runtime.resume_chat(lead, authority()).unwrap();
    h.turn(lead).await.text("resumed");
    let turn = h.turn(lead).await;
    assert_eq!(texts_holding(&turn.messages, "held note"), 1);
    let (turn, stored) = ask_and_read(&mut h, turn).await;
    assert_eq!(stored.refs, woke(&[sender]));
    // The resumed run's saved turn was unfinished.
    assert_eq!(stored.counts(), (0, 1, false, true));
    drop(turn);
}

/// The next period starts complete: `run` ends its turn and asks after the next input.
async fn the_next_period_is_complete(h: &mut Harness, turn: Turn) {
    let run = turn.run;
    h.idle(turn).await;
    let turn = h.prompt(run, "next").await;
    let (turn, stored) = ask_and_read(h, turn).await;
    assert_eq!((stored.refs, stored.summary), (vec![], NOTHING));
    drop(turn);
}

// E2g (a), (d), (g): a restart in mid-turn loses the sources before it, with or without a new
// one, until a turn ends.
#[tokio::test]
async fn a_restart_in_mid_turn_leaves_the_period_incomplete() {
    for new_source in [true, false] {
        let mut h = Harness::new();
        let (lead, turn) = h.lead().await;
        let (turn, _before) = message_from_child(&mut h, turn).await;
        h.restart();
        drop(turn);
        h.runtime.resume_chat(lead, authority()).unwrap();
        let turn = h.turn(lead).await;
        let (turn, after) = if new_source {
            let (turn, child) = message_from_child(&mut h, turn).await;
            (turn, Some(child))
        } else {
            (turn, None)
        };
        let (turn, stored) = ask_and_read(&mut h, turn).await;
        assert_eq!(stored.refs, woke(after.as_slice()));
        assert_eq!(
            stored.summary,
            missing_before_restart(u32::from(new_source))
        );
        the_next_period_is_complete(&mut h, turn).await;
    }
}

// E2g (b), (c1): a restart or a stop in a blocking wait is in mid-period, also when the
// question was answered in the meantime.
#[tokio::test]
async fn a_restart_in_a_blocking_wait_leaves_the_period_incomplete() {
    for stopped_and_answered in [false, true] {
        let mut h = Harness::new();
        let (lead, turn) = h.lead().await;
        let (turn, blocking) = h.ask_with(turn, ask_input(&[true])).await;
        h.idle(turn).await;
        if stopped_and_answered {
            h.runtime.stop(lead, StopScope::SelfOnly).unwrap();
            h.runtime.wait(lead).await.unwrap();
            h.restart();
            h.answer(&blocking);
            h.runtime.resume_chat(lead, authority()).unwrap();
        } else {
            h.restart();
            h.runtime.resume_chat(lead, authority()).unwrap();
            h.phase(lead, AgentRunPhase::Waiting).await;
            h.answer(&blocking);
        }
        let turn = h.turn(lead).await;
        let (turn, stored) = ask_and_read(&mut h, turn).await;
        assert_eq!(stored.refs, vec![]);
        assert_eq!(
            stored.summary,
            missing_before_restart(0),
            "stopped: {stopped_and_answered}"
        );
        drop(turn);
    }
}

// E2g (c2), (g): the runtime's own wake of a failed root replays an idle wait without ending
// the period.
#[tokio::test]
async fn the_automatic_wake_of_a_failed_root_keeps_the_period_incomplete() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    let (turn, _) = h.ok(turn, "plan_read", json!({"view": "tree"})).await;
    turn.fail();
    h.runtime.wait(lead).await.unwrap();

    let sender = RunId::new(99);
    let notice = CompletionNotice::new(Some(lead), sender, 1);
    h.runtime.hold_queued_message(
        lead,
        QueuedMessage::completion(held(lead, sender, "completion"), notice.clone()),
    );
    h.events.drain_pending_snapshot();
    h.runtime.schedule_wake(lead);
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::RootWakeRequested { run_id }) =
            h.events.recv().await.unwrap().kind
            && run_id == lead.to_string()
        {
            break;
        }
    }
    assert!(h.runtime.prepare_held_wake(lead, &authority()).unwrap());
    h.runtime.observe_completion(&notice);
    h.events.drain_pending_snapshot();
    h.runtime.wake_chat(lead, authority()).unwrap();
    h.phase(lead, AgentRunPhase::Waiting).await;
    assert!(
        !h.has_request(lead),
        "the restored turn end asks the model nothing"
    );

    let (turn, stored) = {
        h.send(lead, "carry on");
        let turn = h.turn(lead).await;
        let (turn, child) = message_from_child(&mut h, turn).await;
        let (turn, stored) = ask_and_read(&mut h, turn).await;
        assert_eq!(stored.refs, woke(&[child]));
        (turn, stored)
    };
    assert_eq!(stored.summary, missing_before_restart(1));
    the_next_period_is_complete(&mut h, turn).await;
}

// E2g (e), (i): a restart after a finished turn with nothing blocking loses nothing.
#[tokio::test]
async fn a_restart_at_a_finished_turn_is_complete() {
    for follow_up in [false, true] {
        let mut h = Harness::new();
        let lead = h.idle_lead().await;
        h.restart();
        let turn = if follow_up {
            h.runtime
                .continue_goal(lead, "follow up".into(), authority())
                .unwrap();
            h.turn(lead).await
        } else {
            h.runtime.resume_chat(lead, authority()).unwrap();
            h.phase(lead, AgentRunPhase::Waiting).await;
            h.prompt(lead, "go on").await
        };
        let (turn, stored) = ask_and_read(&mut h, turn).await;
        assert_eq!(
            (stored.refs, stored.summary),
            (vec![], NOTHING),
            "follow up: {follow_up}"
        );
        drop(turn);
    }
}

#[derive(Debug, Clone, Copy)]
enum Open {
    /// The turn was unfinished.
    Turn,
    /// A blocking question was pending.
    Pending,
    /// The question was answered while stopped, and the follow-up repeats the answer's text.
    Answered,
}

// E2g (h): a follow-up that restores the same run judges the saved history, not the new input.
#[tokio::test]
async fn a_follow_up_of_an_open_period_is_incomplete() {
    for open in [Open::Turn, Open::Pending, Open::Answered] {
        let mut h = Harness::new();
        let (lead, turn) = h.lead().await;
        let mut text = "follow up".to_owned();
        match open {
            Open::Turn => {
                h.restart();
                drop(turn);
            }
            Open::Pending | Open::Answered => {
                let (turn, group) = h.ask_with(turn, ask_input(&[true])).await;
                h.idle(turn).await;
                h.runtime.stop(lead, StopScope::SelfOnly).unwrap();
                h.runtime.wait(lead).await.unwrap();
                h.restart();
                if matches!(open, Open::Answered) {
                    h.answer(&group);
                    text = h.runtime.user_question_group(&group).unwrap().unwrap()[0]
                        .answer_message()
                        .unwrap();
                }
            }
        }
        h.runtime.continue_goal(lead, text, authority()).unwrap();
        let turn = h.turn(lead).await;
        let (turn, child) = message_from_child(&mut h, turn).await;
        let (turn, stored) = ask_and_read(&mut h, turn).await;
        assert_eq!(stored.refs, woke(&[child]), "{open:?}");
        assert_eq!(stored.summary, missing_before_restart(1), "{open:?}");
        drop(turn);
    }
}

/// A fresh root asks after one child message: only that source, complete.
async fn starts_fresh(h: &mut Harness, turn: Turn) {
    let (turn, child) = message_from_child(h, turn).await;
    let (turn, stored) = ask_and_read(h, turn).await;
    assert_eq!(stored.refs, woke(&[child]));
    assert_eq!(stored.counts(), (0, 1, false, false));
    drop(turn);
}

// E2g (f1): a seed that never started is the same run without a period to lose.
#[tokio::test]
async fn an_unstarted_seed_starts_a_fresh_period() {
    let mut h = Harness::new();
    let lead = h.idle_lead().await;
    let target = h.runtime.shared.run_ids.next();
    crate::restore::persist_escalation_seed(
        &h.runtime,
        target,
        lead,
        "worker memo",
        &RunConfig::default(),
        &Default::default(),
        None,
    )
    .unwrap();
    h.runtime.resume_chat(target, authority()).unwrap();
    let turn = h.turn(target).await;
    starts_fresh(&mut h, turn).await;
}

// E2g (f2): a new run that continues a saved conversation inherits its pending question, not
// its period.
#[tokio::test]
async fn a_new_run_of_a_conversation_starts_a_fresh_period() {
    let mut h = Harness::new();
    let (source, turn) = h.lead().await;
    let (turn, _) = h.ask_with(turn, ask_input(&[true])).await;
    h.idle(turn).await;
    h.runtime.stop(source, StopScope::SelfOnly).unwrap();
    h.runtime.wait(source).await.unwrap();
    let run = h
        .runtime
        .delegate_chat(
            THREAD,
            crate::Role::Orchestrator,
            "go on".into(),
            authority(),
        )
        .unwrap();
    assert_ne!(run, source);
    assert!(h.runtime.user_answers(run).unwrap()[0].is_pending());
    let turn = h.turn(run).await;
    starts_fresh(&mut h, turn).await;
}

// E2g (f3): a fork of a finished turn is a new run.
#[tokio::test]
async fn a_fork_starts_a_fresh_period() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    h.events.drain_pending_snapshot();
    turn.text("done");
    let context_len = loop {
        if let EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
            run_id,
            context_len,
        }) = h.events.recv().await.unwrap().kind
            && run_id == lead.to_string()
        {
            break context_len;
        }
    };
    let fork = h
        .runtime
        .delegate_chat_seeded(
            "fork-thread",
            crate::Role::Orchestrator,
            "branch".into(),
            authority(),
            Some(crate::restore::ChatForkSeed {
                source_run_id: lead.to_string(),
                context_len: context_len as u64,
            }),
        )
        .unwrap();
    let turn = h.turn(fork).await;
    starts_fresh(&mut h, turn).await;
}

// E2g (l): a saved completion does not hide blocking questions that cannot be read whole.
#[tokio::test]
async fn an_unreadable_blocking_group_leaves_the_period_incomplete() {
    let breakages = [
        "UPDATE user_questions SET payload='{' WHERE id=?1",
        "DELETE FROM user_questions WHERE id=?1",
    ];
    for breakage in breakages {
        let mut h = Harness::new();
        let (lead, turn) = h.lead().await;
        let (turn, healthy) = h.ask_with(turn, ask_input(&[true])).await;
        h.idle(turn).await;
        h.answer(&healthy);
        let turn = h.turn(lead).await;
        let (turn, broken) = h.ask_with(turn, ask_input(&[true, true])).await;
        h.idle(turn).await;
        h.runtime.stop(lead, StopScope::SelfOnly).unwrap();
        h.runtime.wait(lead).await.unwrap();
        let member = h.runtime.user_question_group(&broken).unwrap().unwrap()[1]
            .id
            .clone();
        rusqlite::Connection::open(&h.config.db_path)
            .unwrap()
            .execute(breakage, [&member])
            .unwrap();
        h.restart();
        h.runtime.resume_chat(lead, authority()).unwrap();
        h.phase(lead, AgentRunPhase::Waiting).await;
        assert!(!h.has_request(lead), "{breakage}");
        let listed = h.runtime.user_answers(lead).unwrap();
        assert!(listed.iter().all(|q| q.group_id == healthy), "{breakage}");

        let turn = h.prompt(lead, "go on").await;
        assert_eq!(
            texts_holding(&turn.messages, "that one"),
            1,
            "the healthy answer is not injected again"
        );
        let (turn, after) = h.ask(turn).await;
        let stored = h.stored(&after);
        assert_eq!(stored.refs, vec![]);
        assert_eq!(stored.summary, missing_before_restart(0), "{breakage}");
        h.idle(turn).await;
        h.answer(&after);
    }
}

// R10: the public creation keeps its form, and a child records nothing.
#[tokio::test]
async fn only_a_root_attaches_what_woke_it() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    let (turn, _) = message_from_child(&mut h, turn).await;
    let created = h
        .runtime
        .request_user_questions(
            lead,
            "host".into(),
            vec![crate::runtime::questions::QuestionPrompt {
                heading: "scope".into(),
                body: "which one?".into(),
                options: vec![],
                blocking: false,
            }],
        )
        .unwrap();
    let storage::lane_delivery::LaneQuestionCreated::Created(questions) = created else {
        panic!("capacity");
    };
    let stored = h.stored(&questions[0].group_id);
    assert_eq!((stored.refs, stored.summary), (vec![], NOTHING));

    turn.tool("delegate-again", "delegate", delegate(false));
    let child = h.child_turn(lead).await;
    let run = child.run;
    child.tool("delegate-inner", "send", note(lead, "from the child again"));
    let child = h.turn(run).await;
    child.tool("ask-inner", "ask_user", ask_input(&[false]));
    let child = h.turn(run).await;
    let asked: Value = serde_json::from_str(&result_of(&child.messages, "ask-inner").1).unwrap();
    let stored = h.stored(asked["group_id"].as_str().unwrap());
    assert_eq!((stored.refs, stored.summary), (vec![], NOTHING));
    drop(child);
}

// R10: two asks of one period both carry it, and a replacing group stores the current one.
#[tokio::test]
async fn every_ask_of_a_period_carries_it() {
    let mut h = Harness::new();
    let (_lead, turn) = h.lead().await;
    let (turn, first) = message_from_child(&mut h, turn).await;
    let (turn, one) = h.ask(turn).await;
    let (turn, two) = h.ask(turn).await;
    assert_eq!(h.stored(&one), h.stored(&two));
    assert_eq!(h.stored(&one).refs, woke(&[first]));
    let (turn, second) = message_from_child(&mut h, turn).await;
    let mut replacing = ask_input(&[false]);
    replacing["supersedes"] = json!(two);
    let (turn, three) = h.ask_with(turn, replacing).await;
    assert_eq!(h.stored(&three).refs, woke(&[first, second]));
    assert_eq!(h.stored(&two).refs, woke(&[first]));
    drop(turn);
}

/// A gate held on a thread of its own, so that no guard lives across an await.
struct Held(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>);

impl Held {
    fn release(self) {
        drop(self.0);
        self.1.join().unwrap();
    }
}

fn hold(gate: std::sync::Arc<std::sync::Mutex<()>>) -> Held {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (taken, holding) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _guard = gate.lock().unwrap();
        taken.send(()).unwrap();
        // Returns once the sender is dropped.
        let _ = released.recv();
    });
    holding.recv().unwrap();
    Held(release, thread)
}

// R10: an ask that only attaches sources takes no plan authority; one that names refs does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_ask_that_names_something_waits_for_the_plan_authority() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    let (turn, child) = message_from_child(&mut h, turn).await;
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = reached.clone();
    let execution = h.runtime.execution_snapshot(lead).unwrap();
    let gate = h.runtime.shared.plan_authority.get(THREAD);
    let held = hold(gate.clone());

    h.runtime
        .on_execution(HookPoint::AskBeforeCommit, &execution, move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
    h.events.drain_pending_snapshot();
    turn.tool("woke", "ask_user", ask_input(&[false]));
    // The run's next request can wait on the gate for reasons of its own, so the created
    // question is what shows that the commit was not held.
    let group = loop {
        if let EventKind::Tool(ToolEvent::UserQuestionUpdated { question }) =
            h.events.recv().await.unwrap().kind
        {
            break question.group_id;
        }
    };
    assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(h.stored(&group).refs, woke(&[child]));
    held.release();
    let turn = h.turn(lead).await;

    // An ask that names something commits behind the gate, so its commit is only reached after
    // the test has opened it.
    let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (seen, open) = (reached.clone(), opened.clone());
    h.runtime
        .on_execution(HookPoint::AskBeforeCommit, &execution, move || {
            assert!(open.load(std::sync::atomic::Ordering::SeqCst));
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
    let held = hold(gate.clone());
    let mut named = ask_input(&[false]);
    named["refs"] = json!([{"kind": "run", "run_id": child.to_string()}]);
    turn.tool("named", "ask_user", named);
    opened.store(true, std::sync::atomic::Ordering::SeqCst);
    held.release();
    let turn = h.turn(lead).await;
    assert!(!result_of(&turn.messages, "named").0);
    assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst), 2);
    drop(turn);
}

// E2d, E2f: a source that could not be kept leaves a lower bound without failing the ask.
#[tokio::test]
async fn a_named_report_is_marked_beside_sources_that_cannot_be_kept() {
    let mut h = Harness::new();
    let (lead, turn) = h.lead().await;
    let lane = h.lane(lead, "one").await;
    let seq = h.report(&lane, event_bus::LaneStatus::Ready);
    let mut record = crate::wake::WakeRecord::start(true, crate::wake::WAKE_ID_CAP, false);
    record.note_lane_report(&lane.lane_id, Some(0));
    record.note_lane_report(&"a".repeat(129), Some(1));
    record.note_lane_report(&lane.lane_id, Some(seq));
    let refs = [
        storage::question_refs::AskRef::Run {
            run_id: lead.to_string(),
        },
        storage::question_refs::AskRef::LaneReport {
            lane_id: lane.lane_id.clone(),
            seq,
        },
    ];
    let keys: Vec<_> = refs.iter().map(crate::wake::ExplicitKey::of).collect();
    let (also_woke, wake) = record.attach(&keys);
    assert_eq!(also_woke, [false, true]);
    let mailbox = h.runtime.run_mailbox(lead).unwrap();
    let created = h
        .runtime
        .request_user_question_group(
            &crate::conversation_plan::Caller {
                run: lead,
                mailbox: &mailbox,
            },
            "choose".into(),
            vec![crate::runtime::questions::QuestionPrompt {
                heading: "scope".into(),
                body: "which one?".into(),
                options: vec![],
                blocking: false,
            }],
            refs.into_iter()
                .zip([QuestionRefOrigin::Lead, QuestionRefOrigin::LeadAndWake])
                .collect(),
            None,
            wake,
        )
        .unwrap();
    let storage::lane_delivery::LaneQuestionCreated::Created(questions) = created else {
        panic!("capacity");
    };
    let stored = h.stored(&questions[0].group_id);
    assert_eq!(
        stored.refs,
        [
            (QuestionRefOrigin::Lead, run_target(lead)),
            (QuestionRefOrigin::LeadAndWake, report_target(&lane, seq)),
        ]
    );
    assert_eq!(stored.counts(), (0, 2, true, false));
    drop(turn);
}

/// Replaces the values that differ between two runs of one script, in the order they were
/// made.
fn normalized(h: &Harness, extra: &[String]) -> String {
    let log = h
        .log
        .lock()
        .unwrap()
        .iter()
        .map(|(run, messages)| (run.to_string(), messages.clone()))
        .collect::<Vec<_>>();
    let mut text = serde_json::to_string(&log).unwrap();
    let mut values: Vec<String> = extra.to_vec();
    values.push(h.config.db_path.parent().unwrap().display().to_string());
    values.extend(h.column("SELECT notification_id FROM lane_notifications ORDER BY rowid"));
    values.extend(h.column("SELECT lane_id FROM lanes ORDER BY rowid"));
    values.extend(h.column("SELECT thread_id FROM lanes ORDER BY rowid"));
    for payload in h.column("SELECT payload FROM user_questions ORDER BY rowid") {
        let question: event_bus::UserQuestion = serde_json::from_str(&payload).unwrap();
        values.push(question.group_id["qgroup-".len()..].to_owned());
        values.push(question.created_at_ns.to_string());
    }
    let mut seen = std::collections::HashSet::new();
    values.retain(|value| seen.insert(value.clone()));
    let mut by_length: Vec<(usize, &String)> = values.iter().enumerate().collect();
    by_length.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
    for (index, value) in by_length {
        text = text.replace(value.as_str(), &format!("<{index}>"));
    }
    text
}

/// The `message_id`s shown to any run, in the order first shown.
fn message_ids(h: &Harness) -> Vec<String> {
    let mut ids = Vec::new();
    for (_, messages) in h.log.lock().unwrap().iter() {
        for block in messages.iter().flat_map(|message| &message.content) {
            let text = match block {
                ContentBlock::Text { text } => text.clone(),
                other => serde_json::to_string(other).unwrap(),
            };
            for part in text.split("msg-").skip(1) {
                let id: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect();
                let id = format!("msg-{id}");
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

/// A conversation that reads messages, a child's question and a lane's question, asking
/// between them; returns everything any model was sent.
async fn conversation(seam: Option<(bool, usize)>) -> (String, usize) {
    let mut h = Harness::with_seam(seam);
    let (lead, turn) = h.lead().await;
    turn.tool("delegate", "delegate", delegate(true));
    let child = h.child_turn(lead).await;
    let run = child.run;
    let turn = h.turn(lead).await;
    child.tool("send", "send", note(lead, "a note from the child"));
    let child = h.turn(run).await;
    child.tool("ask-child", "ask_user", ask_input(&[false]));
    let child = h.turn(run).await;
    let (turn, _) = h.ok(turn, "wait", json!({})).await;
    let (turn, _) = h.ok(turn, "inbox", json!({})).await;
    let (turn, _) = h.ok(turn, "ask_user", ask_input(&[false])).await;
    let (turn, _) = h.ok(turn, "user_answers", json!({})).await;
    let (turn, pending) = h
        .ok(
            turn,
            "subagent_questions",
            json!({"run_id": run.to_string()}),
        )
        .await;
    let question = &pending[0];
    let (turn, _) = h
        .ok(
            turn,
            "answer_subagent_question",
            json!({"group_id": question["group_id"], "answers": [
                {"question_id": question["id"], "answer": "that one"}
            ]}),
        )
        .await;

    // A lane root woken by its own child asks its lead.
    let lane = h
        .runtime
        .open_lane(
            lead,
            "lane",
            event_bus::LaneBrief {
                verification_requirements: Default::default(),
                objective: "work".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::LanePolicy::Attached,
            },
        )
        .unwrap();
    // The lead ends its turn here, so the lane's question reaches it one way only, by waking it.
    // A running lead gets it from a delivery task, in a request that differs from run to run.
    h.idle(turn).await;
    let lane_turn = h.turn(lane.root_run_id).await;
    // The child stays in its turn: its completion would reach the lane root at a time that
    // differs from run to run, and this test compares everything the models are sent.
    lane_turn.tool("delegate-lane", "delegate", delegate(true));
    let inner_turn = h.child_turn(lane.root_run_id).await;
    let inner = inner_turn.run;
    let lane_turn = h.turn(lane.root_run_id).await;
    inner_turn.tool(
        "send-lane",
        "send",
        note(lane.root_run_id, "a note from the lane's child"),
    );
    let inner_turn = h.turn(inner).await;
    let (lane_turn, _) = h.ok(lane_turn, "inbox", json!({})).await;
    let (lane_turn, _) = h.ask(lane_turn).await;
    let turn = h.turn(lead).await;
    let (turn, _) = h.ok(turn, "lane_questions", json!({})).await;
    let shown = result_of(&turn.messages, &format!("call-{}", h.calls()));
    let page: Value = serde_json::from_str(&shown.1).unwrap();
    let question = &page["questions"][0];
    let (turn, _) = h
        .ok(
            turn,
            "lane_answer",
            json!({
                "group_id": question["group_id"],
                "management_revision": question["management_revision"],
                "routing_revision": question["routing_revision"],
                "operation_id": "answer-the-lane",
                "action": {"kind": "answer", "answers": [
                    {"question_id": question["id"], "text": "that one"}
                ]}
            }),
        )
        .await;
    drop((child, inner_turn, lane_turn, turn));

    let wake_rows = h
        .column("SELECT first_question_id FROM user_question_wake")
        .len();
    let mut values = vec![
        lead.to_string(),
        run.to_string(),
        lane.root_run_id.to_string(),
        inner.to_string(),
    ];
    values.extend(message_ids(&h));
    (normalized(&h, &values), wake_rows)
}

// E2i: nothing a model reads differs from a run that records nothing.
#[tokio::test]
async fn the_wake_record_changes_nothing_a_model_reads() {
    let (recorded, rows) = conversation(None).await;
    let (control, control_rows) = conversation(Some((false, 0))).await;
    assert!(rows >= 2, "{rows}");
    assert_eq!(control_rows, 0);
    assert_eq!(recorded, control);
}

/// A question of a lane root whose body is `body`, with fixed text that escapes to many bytes.
fn large_question(body: &str) -> Value {
    json!({"title": "\u{1}".repeat(1000), "questions": [{
        "heading": "h", "body": body, "blocking": false,
        "options": vec!["\u{1}".repeat(256); 3],
    }]})
}

/// The bytes the lane question takes of a `lane_questions` page, as storage measures it.
fn page_slot_bytes(h: &Harness, group: &str) -> usize {
    let mut question = h
        .runtime
        .user_question_group(group)
        .unwrap()
        .unwrap()
        .remove(0);
    question.recipient_run_ids.clear();
    serde_json::to_string(&(Vec::<event_bus::UserQuestion>::new(), question))
        .unwrap()
        .len()
}

/// A lane root woken by its child asks questions at and just over the page limit, and its lead
/// reads and answers them. Returns what both see, by size where it carries IDs.
async fn at_the_page_limit(seam: Option<(bool, usize)>) -> (Vec<usize>, String, bool) {
    let limit = storage::lane_delivery::LANE_QUESTIONS_PAGE_BYTES - 1024;
    let mut h = Harness::with_seam(seam);
    let (lead, turn) = h.lead().await;
    let lane = h
        .runtime
        .open_lane(
            lead,
            "lane",
            event_bus::LaneBrief {
                verification_requirements: Default::default(),
                objective: "work".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::LanePolicy::Attached,
            },
        )
        .unwrap();
    let lane_turn = h.turn(lane.root_run_id).await;
    let (lane_turn, _) = message_from_child(&mut h, lane_turn).await;

    let (lane_turn, small) = h.ask_with(lane_turn, large_question("x")).await;
    let pad = limit - page_slot_bytes(&h, &small);
    let body = format!("{}{}", "\u{1}".repeat(pad / 6), "x".repeat(1 + pad % 6));
    let (lane_turn, exact) = h.ask_with(lane_turn, large_question(&body)).await;
    let mut sizes = vec![page_slot_bytes(&h, &exact)];
    assert_eq!(sizes, [limit]);
    let (lane_turn, failed, refusal) = h
        .call(lane_turn, "ask_user", large_question(&format!("{body}x")))
        .await;
    assert!(failed, "{refusal}");
    let recorded = h.stored(&exact).summary.is_some();

    let (mut turn, mut page) = h.ok(turn, "lane_questions", json!({})).await;
    // The pages are ordered by random group IDs, so only what they add up to is comparable.
    let (mut pages, mut listed, mut bytes) = (0, 0, 0);
    loop {
        pages += 1;
        listed += page["questions"].as_array().unwrap().len();
        bytes += result_of(&turn.messages, &format!("call-{}", h.calls()))
            .1
            .len();
        let Some(cursor) = page["next_cursor"].as_str().map(str::to_owned) else {
            break;
        };
        (turn, page) = h
            .ok(turn, "lane_questions", json!({"cursor": cursor}))
            .await;
    }
    sizes.extend([pages, listed, bytes]);
    let question = h
        .runtime
        .user_question_group(&exact)
        .unwrap()
        .unwrap()
        .remove(0);
    let (turn, _) = h
        .ok(
            turn,
            "lane_answer",
            json!({
                "group_id": question.group_id,
                "management_revision": question.management_revision,
                "routing_revision": question.routing_revision,
                "operation_id": "answer-the-large-one",
                "action": {"kind": "answer", "answers": [
                    {"question_id": question.id, "text": "that one"}
                ]}
            }),
        )
        .await;
    sizes.push(
        result_of(&turn.messages, &format!("call-{}", h.calls()))
            .1
            .len(),
    );
    drop((lane_turn, turn));
    (sizes, refusal, recorded)
}

// E2i: the wake record takes no room of a lane question's page.
#[tokio::test]
async fn a_lane_question_at_the_page_limit_is_the_same_with_and_without_a_record() {
    let (sizes, refusal, recorded) = at_the_page_limit(None).await;
    let (control_sizes, control_refusal, control_recorded) =
        at_the_page_limit(Some((false, 0))).await;
    assert!(recorded && !control_recorded);
    assert_eq!((sizes, refusal), (control_sizes, control_refusal));
}
