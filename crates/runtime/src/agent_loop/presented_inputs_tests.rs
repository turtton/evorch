//! Input the runtime adds to a context without the run's user typing it is published once, with
//! the text the context holds; what a tool result already shows is not published.
use super::super::presented_inputs::source;
use super::super::*;
use super::elapsed_budget_tests::child_fixture;
use crate::escalation_review::support::SingleQuestion as _;
use event_bus::{
    AgentMessageKind, EventKind, EventReceiver, MessageEvent, PresentedInput, PresentedInputKind,
};
use serde_json::json;

/// What was published: the run, the source and the text.
type Shown = (String, PresentedInput, String);

fn shown(events: &mut EventReceiver) -> Vec<Shown> {
    events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Message(MessageEvent::InputPresented {
                run_id,
                source,
                text,
            }) => Some((run_id, source, text)),
            _ => None,
        })
        .collect()
}

/// The text of the newest message of the context, which the model is sent as input.
fn last_input(state: &LoopState) -> String {
    let message = state.context.messages.last().expect("an input was added");
    assert_eq!(message.role, providers::Role::User);
    match &message.content[..] {
        [ContentBlock::Text { text }] => text.clone(),
        other => panic!("not one text block: {other:?}"),
    }
}

/// Points the fixture's loop at another live run of the same runtime: the Worker under
/// `parent`, or the Orchestrator root.
fn act_as(state: &mut LoopState, runtime: &crate::AgentRuntime, run: RunId, parent: Option<RunId>) {
    let role = if parent.is_some() {
        Role::Worker
    } else {
        Role::Orchestrator
    };
    state.task.parent = parent;
    state.task.run_id = run;
    state.task.role = role;
    state.task.publication = runtime.execution_snapshot(run).unwrap().publication();
    state.task.mailbox = runtime.run_mailbox(run).unwrap();
    state.policy = runtime.execution_policy(role);
    state.context = AgentContext::new(run, role);
}

/// The runtime with a run store, as questions need, and the storage that keeps it writable.
fn with_store(
    runtime: crate::AgentRuntime,
    dir: &tempfile::TempDir,
) -> (crate::AgentRuntime, storage::Storage) {
    let config = storage::StorageConfig {
        db_path: dir.path().join("presented.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let store = crate::RunStore::open(&config, storage.handle()).unwrap();
    (runtime.with_run_store(store), storage)
}

// Given: a message between a parent and its child, through each way of sending one
// When: the recipient's loop injects it, or a wait returns it first
// Then: the injected message is published once with its sender and the context's text, and the
//       waited one, which the tool result shows, is not published
#[tokio::test]
async fn an_injected_message_is_presented_once_and_a_waited_one_never() {
    use AgentMessageKind::{Reply, Send, Steering};
    let cases = [
        (true, "send", Send, "send", PresentedInputKind::Send),
        (true, "send", Reply, "reply", PresentedInputKind::Reply),
        (
            true,
            "send",
            Steering,
            "steering",
            PresentedInputKind::Steering,
        ),
        (false, "send", Send, "send", PresentedInputKind::Send),
        (false, "send", Reply, "reply", PresentedInputKind::Reply),
        (true, "send_message", Send, "send", PresentedInputKind::Send),
    ];
    for (from_parent, tool, kind, argument, presented_kind) in cases {
        for waited in [false, true] {
            let case = format!("{tool} {argument} from_parent={from_parent} waited={waited}");
            let (_cancel, runtime, mut state) = child_fixture().await;
            let parent = state.task.parent.unwrap();
            let child = state.task.run_id;
            let ((from, from_parent_of), (to, to_parent_of)) = if from_parent {
                ((parent, None), (child, Some(parent)))
            } else {
                ((child, Some(parent)), (parent, None))
            };
            let mut input = json!({"run_id": to.to_string(), "message": "report\nsecond line"});
            if tool == "send" {
                input["kind"] = json!(argument);
            }
            if kind == Reply {
                let earlier = runtime
                    .send_agent_message(to, from, Send, "question", None)
                    .unwrap();
                runtime.run_mailbox(from).unwrap().drain_all();
                input["reply_to"] = json!(earlier);
            }
            act_as(&mut state, &runtime, from, from_parent_of);
            let sent = crate::meta::dispatch(&mut state, tool, input).await;
            assert!(!sent.result.is_error, "{case}: {}", sent.result.content);
            act_as(&mut state, &runtime, to, to_parent_of);
            let mut events = state.shared.bus.subscribe();

            if waited {
                let received = crate::meta::dispatch(&mut state, "wait", json!({})).await;
                assert!(
                    received.result.content.contains("second line"),
                    "{case}: {}",
                    received.result.content
                );
                state.context.push_tool_result("wait", received.result);
                received.observations.presented(&mut state);
                assert!(!state.flush_aside(), "{case}");
                assert_eq!(shown(&mut events), [], "{case}");
                continue;
            }
            assert!(state.flush_aside(), "{case}");
            let expected = PresentedInput {
                summary: Some("report".into()),
                sender_run_id: Some(from.to_string()),
                item_id: Some(sent.result.content),
                ..source(presented_kind)
            };
            let text = last_input(&state);
            assert!(
                text.starts_with("[agent-message id=") && text.ends_with("\nreport\nsecond line"),
                "{case}: {text}"
            );
            assert_eq!(
                shown(&mut events),
                [(to.to_string(), expected, text)],
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn a_large_message_reaches_the_context_and_the_event_in_full() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    let body = "x".repeat(300 * 1024);
    runtime
        .send_agent_message(
            state.task.parent.unwrap(),
            state.task.run_id,
            AgentMessageKind::Send,
            body.clone(),
            None,
        )
        .unwrap();
    let mut events = state.shared.bus.subscribe();
    assert!(state.flush_aside());
    let text = last_input(&state);
    assert!(text.ends_with(&body));
    let rows = shown(&mut events);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, text);
    assert_eq!(rows[0].1.truncated_from_bytes, None);
    assert_eq!(rows[0].1.summary.as_ref().unwrap().len(), 200);
}

#[tokio::test]
async fn a_completion_notice_is_presented_as_the_childs() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    let parent = state.task.parent.unwrap();
    let child = state.task.run_id;
    let mailbox = runtime.run_mailbox(parent).unwrap();
    let mut version = mailbox.subscribe_version();
    runtime.stop(child, crate::StopScope::SelfOnly).unwrap();
    while mailbox.recovery_messages().is_empty() {
        version.changed().await.unwrap();
    }
    act_as(&mut state, &runtime, parent, None);
    let mut events = state.shared.bus.subscribe();
    state.inject_completion_notices();
    let rows = shown(&mut events);
    let [(run, presented, text)] = &rows[..] else {
        panic!("one row per notice: {rows:?}");
    };
    assert_eq!(run, &parent.to_string());
    assert_eq!(text, &last_input(&state));
    assert!(presented.item_id.as_ref().unwrap().starts_with("msg-"));
    assert_eq!(
        presented,
        &PresentedInput {
            summary: Some("finished: stopped".into()),
            sender_run_id: Some(child.to_string()),
            item_id: presented.item_id.clone(),
            ..source(PresentedInputKind::CompletionNotice)
        }
    );
}

#[tokio::test]
async fn a_question_notice_is_presented_as_the_childs() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, _storage) = with_store(runtime, &dir);
    let parent = state.task.parent.unwrap();
    let child = state.task.run_id;
    let question = runtime
        .request_user_question(child, "scope?".into(), vec![], false)
        .unwrap();
    act_as(&mut state, &runtime, parent, None);
    let mut events = state.shared.bus.subscribe();
    state.inject_question_notices();
    let expected = PresentedInput {
        summary: Some("question (not blocking)".into()),
        sender_run_id: Some(child.to_string()),
        item_id: Some(question.id),
        ..source(PresentedInputKind::QuestionNotice)
    };
    assert_eq!(
        shown(&mut events),
        [(parent.to_string(), expected, last_input(&state))]
    );
}

#[tokio::test]
async fn a_parent_answer_is_presented_once_and_not_again_from_history() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let (runtime, _storage) = with_store(runtime, &dir);
    let parent = state.task.parent.unwrap();
    let question = runtime
        .request_user_question(state.task.run_id, "scope?".into(), vec![], false)
        .unwrap();
    runtime
        .answer_subagent_question(parent, &question.id, "narrow scope\ndetails")
        .await
        .unwrap();
    let mut events = state.shared.bus.subscribe();
    assert!(state.flush_user_answers().unwrap());
    let expected = PresentedInput {
        summary: Some("narrow scope".into()),
        sender_run_id: Some(parent.to_string()),
        item_id: Some(question.id),
        ..source(PresentedInputKind::ParentAnswer)
    };
    assert_eq!(
        shown(&mut events),
        [(state.task.run_id.to_string(), expected, last_input(&state))]
    );
    // A restored run knows the answer only from its history.
    state.answered_questions.clear();
    assert!(!state.flush_user_answers().unwrap());
    assert_eq!(shown(&mut events), []);
}

#[tokio::test]
async fn the_users_own_answer_is_not_presented() {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("host-answer.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let store = crate::RunStore::open(&config, storage.handle()).unwrap();
    let (_cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) =
        super::super::delegate_cleanup_tests::store_fixture(cancel_rx, store);
    let question = runtime
        .request_user_question(state.task.run_id, "scope?".into(), vec![], false)
        .unwrap();
    runtime
        .answer_user_question_group_from_host(
            &question.group_id,
            &[storage::GroupAnswerItem {
                question_id: question.id.clone(),
                answer: "HOST-ANSWER".into(),
                expected_routing_revision: None,
            }],
        )
        .unwrap();
    let mut events = state.shared.bus.subscribe();
    assert!(state.flush_user_answers().unwrap());
    assert!(last_input(&state).contains("HOST-ANSWER"));
    assert_eq!(shown(&mut events), []);
}

#[tokio::test]
async fn a_workspace_update_is_presented_with_its_entries() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    state.allowed_directories = Some(sandbox::AllowedRegions {
        paths: sandbox::LivePaths::new(vec!["/a".into(), "/b".into()]),
        access: sandbox::PathAccess::ReadWrite,
    });
    state.policy = runtime.execution_policy(Role::Worker);
    let mut events = state.shared.bus.subscribe();
    state.append_allowed_directories_context();
    let expected = PresentedInput {
        summary: Some("+ /a (read-write), + /b (read-write)".into()),
        ..source(PresentedInputKind::WorkspaceUpdate)
    };
    assert_eq!(
        shown(&mut events),
        [(state.task.run_id.to_string(), expected, last_input(&state))]
    );
    state.append_allowed_directories_context();
    assert_eq!(shown(&mut events), []);
}
