//! What a restore without a restart activation marks of a root's completed batch (ADR 0048, case
//! (2); #2358), by the entry that restores it and the evidence of its restart intent, and what a
//! new run that inherits the history carries.

use super::resume::wait_for_waiting;
use super::sdk_checkpoint_child::{CALL, Evidence, HeldParent, intent_of, stop_held};
use super::sdk_finished::{save_pins, saved, sdk_answered};
use super::*;
use crate::sdk_test_support::{host_services, record_session};
use providers::sdk_boundary::BoundaryFactKind::{CompletedBatch, Unactivated};
use providers::{ContentBlock, Message, Role as MessageRole, ToolResultContent};

fn held() -> (Fixture, Arc<HeldParent>) {
    host_services();
    let model = Arc::new(HeldParent::default());
    (Fixture::with_model(model.clone()), model)
}

/// Saves the finished `root` as stopped mid-run with `evidence`, on the SDK backend and with a
/// session record.
fn save_mid_run(fixture: &Fixture, root: RunId, evidence: Evidence) {
    save_pins(fixture, root, sdk_answered());
    evidence.plant(fixture, root);
    record_session(root);
}

#[derive(Debug, Clone, Copy)]
enum RootWake {
    Delivery,
    User,
}

// Given: a root saved mid-run after a batch, with each evidence its restart intent can hold
// When: a wake that is not its user's, or its user's message, restores it
// Then: its batch is marked unless the intent proves it applied, whoever woke it; only the user's
//       wake of a proven batch asks about a summary of it
#[tokio::test]
async fn a_roots_restore_marks_its_batch_only_without_its_stop_evidence() {
    let catalog = || vec![vec![Unactivated]];
    for (wake, evidence, questions) in [
        (RootWake::Delivery, Evidence::Applied, catalog()),
        (RootWake::Delivery, Evidence::Absent, catalog()),
        (RootWake::Delivery, Evidence::Stale, catalog()),
        (
            RootWake::User,
            Evidence::Applied,
            vec![vec![Unactivated, CompletedBatch], vec![Unactivated]],
        ),
        (RootWake::User, Evidence::Absent, catalog()),
    ] {
        let what = format!("{wake:?} {evidence:?}");
        let (fixture, model) = held();
        let runtime = &fixture.runtime;
        let root = fixture.terminal().await;
        // The premise of the evidence: a finished root keeps its intent.
        assert_eq!(intent_of(&fixture, root).run_id, root, "{what}");
        save_mid_run(&fixture, root, evidence);
        model.hold();

        match wake {
            RootWake::Delivery => runtime.wake_chat(root, RunConfig::default()),
            RootWake::User => runtime.continue_goal(root, "next".into(), RunConfig::default()),
        }
        .unwrap();
        model.reached.notified().await;
        stop_held(runtime, root).await;

        assert_eq!(
            saved(&fixture, root).1.sdk_batch_return_unknown,
            evidence.mark(),
            "{what}"
        );
        assert_eq!(*model.questions.lock().unwrap(), questions, "{what}");
    }
}

// Given: a finished root saved mid-run after a batch, with each evidence, and its waiting child
// When: a delivery of the child's message restores the root
// Then: its batch is marked unless its admission proves it applied, and the intent is consumed
#[tokio::test]
async fn a_delivery_to_a_root_marks_its_batch_only_without_its_stop_evidence() {
    for evidence in [Evidence::Applied, Evidence::Absent, Evidence::Stale] {
        let what = format!("{evidence:?}");
        let (fixture, model) = held();
        let runtime = &fixture.runtime;
        let root =
            runtime.delegate_background(Role::Orchestrator, "lead".into(), RunConfig::default());
        // Created before the root's task has run: nothing was awaited yet.
        let child = runtime
            .delegate_background_as_child(
                root,
                Role::Worker,
                "report back",
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..RunConfig::default()
                },
            )
            .unwrap();
        assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Done);
        wait_for_waiting(runtime, child).await;
        save_mid_run(&fixture, root, evidence);
        model.hold();

        runtime
            .send_agent_message(
                child,
                root,
                event_bus::AgentMessageKind::Send,
                "report",
                None,
            )
            .unwrap();
        model.reached.notified().await;
        stop_held(runtime, root).await;

        assert_eq!(
            saved(&fixture, root).1.sdk_batch_return_unknown,
            evidence.mark(),
            "{what}"
        );
        assert_eq!(
            *model.questions.lock().unwrap(),
            [vec![Unactivated]],
            "{what}"
        );
        assert_eq!(intent_of(&fixture, root).checkpoint, None, "{what}");
    }
}

// Given: a finished chat whose history ends in a completed batch its record marks
// When: a message of the same thread starts a new run that inherits the history
// Then: the new run carries no mark, and the finished one keeps its own
#[tokio::test]
async fn a_new_run_of_the_thread_does_not_inherit_a_batch_mark() {
    const THREAD: &str = "thread";
    let model = Arc::new(HeldParent::default());
    let fixture = Fixture::with_model(model.clone());
    let runtime = &fixture.runtime;
    let chat = |prompt: &str| {
        runtime
            .delegate_chat(THREAD, Role::Worker, prompt.into(), RunConfig::default())
            .unwrap()
    };
    let finished = chat("goal");
    assert_eq!(runtime.wait(finished).await.unwrap(), AgentRunPhase::Done);
    let mark = Some(vec![CALL.to_owned()]);
    {
        let (mut record, mut descriptor) = saved(&fixture, finished);
        let mut history: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
        history.pop();
        history.push(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: CALL.into(),
                name: "read".into(),
                input: serde_json::json!({}),
            }],
        });
        history.push(Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: CALL.into(),
                content: vec![ToolResultContent::Text {
                    text: "read it".into(),
                }],
                is_error: false,
            }],
        });
        record.messages_json = serde_json::to_string(&history).unwrap();
        descriptor.sdk_batch_return_unknown.clone_from(&mark);
        record.config_json = serde_json::to_string(&descriptor).unwrap();
        fixture
            .storage
            .handle()
            .upsert_run_context(&record)
            .unwrap();
    }
    model.hold();

    let next = chat("next");
    assert_ne!(next, finished);
    model.reached.notified().await;
    stop_held(runtime, next).await;

    let (record, descriptor) = saved(&fixture, next);
    assert_eq!(descriptor.sdk_batch_return_unknown, None);
    let history: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    assert_eq!(crate::sdk_boundary::last_batch_calls(&history), mark);
    assert_eq!(saved(&fixture, finished).1.sdk_batch_return_unknown, mark);
}
