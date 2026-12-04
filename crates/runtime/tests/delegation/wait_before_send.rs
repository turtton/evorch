use std::sync::Arc;

use event_bus::{
    AgentMessageKind, AgentRunPhase, EventBus, EventKind, LifecycleEvent, ToolEvent, WaitingCause,
};
use providers::{ContentBlock, FinishReason, Message, ToolResultContent};
use runtime::{AgentRuntime, Role, RunConfig, RunId};
use serde_json::json;
use tokio::sync::Notify;
use tools::ToolExecutor;

use crate::support::{ReviewStorage, ScriptedModel, text_response, tool_response, tool_responses};

fn results_for<'a>(observed: &'a [Vec<Message>], ids: &[&str]) -> Vec<(&'a str, bool, &'a str)> {
    observed
        .iter()
        .flatten()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if ids.contains(&tool_call_id.as_str()) => {
                let [ToolResultContent::Text { text }] = content.as_slice() else {
                    panic!("expected a single text result for {tool_call_id}");
                };
                Some((tool_call_id.as_str(), *is_error, text.as_str()))
            }
            _ => None,
        })
        .collect()
}

async fn wait_send_wait(send: &'static str, caller_is_parent: bool) {
    let bus = Arc::new(EventBus::new(128));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([]));
    model.gate_key("RESPONDER", Arc::new(Notify::new())).await;
    let parent_id = RunId::new(1);
    let child_id = RunId::new(2);
    let (caller, responder) = if caller_is_parent {
        (parent_id, child_id)
    } else {
        (child_id, parent_id)
    };
    let wait_input = json!({"run_id":responder.to_string()});
    model
        .add_keyed(
            "CALLER",
            [
                Ok(tool_responses([
                    ("early-wait", "wait", wait_input.clone()),
                    ("repeat-wait", "wait", wait_input.clone()),
                    (
                        "request",
                        send,
                        json!({"run_id":responder.to_string(), "message":"ready?"}),
                    ),
                    ("reply-wait", "wait", wait_input),
                ])),
                Ok(text_response("caller done", FinishReason::Stop)),
            ],
        )
        .await;
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids();
    let (parent_prompt, child_prompt) = if caller_is_parent {
        ("CALLER", "RESPONDER")
    } else {
        ("RESPONDER", "CALLER")
    };
    // Refusing two identical waits must not trigger the stalled-wait limit
    // before the request runs: neither refusal actually attempted a wait.
    let mut config = RunConfig::default();
    config.budget.max_identical_tool_call_repeats = 2;
    let parent =
        runtime.delegate_background(Role::Orchestrator, parent_prompt.into(), config.clone());
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, child_prompt, config)
        .unwrap();
    assert_eq!((parent, child), (parent_id, child_id));

    // Hold the reply until the caller has sent its request. If the
    // first wait parks, it cannot make progress: fail on that event, not a timeout.
    let mut request_id = None;
    let reply_to = loop {
        match events.recv().await.unwrap().kind {
            EventKind::AgentMessage(event_bus::AgentMessageEvent::Delivered {
                message, ..
            }) if message.sender_run_id == caller.to_string()
                && message.recipient_run_id == responder.to_string() =>
            {
                assert!(
                    request_id.is_none(),
                    "the request must be delivered only once"
                );
                request_id = Some(message.message_id);
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                waiting: Some(WaitingCause::WaitTool { call_id, .. }),
                ..
            }) if run_id == caller.to_string() => {
                assert_eq!(
                    call_id.as_deref(),
                    Some("reply-wait"),
                    "wait parked before {send}"
                );
                break request_id.expect("send must run before the reply wait");
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == caller.to_string()
                    && matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ) =>
            {
                panic!("caller reached {to:?} before waiting for the reply");
            }
            _ => {}
        }
    };
    runtime
        .send_agent_message(
            responder,
            caller,
            AgentMessageKind::Reply,
            "I am ready",
            Some(reply_to),
        )
        .unwrap();
    assert_eq!(runtime.wait(caller).await, Ok(AgentRunPhase::Done));
    runtime.cancel(responder).unwrap();
    assert_eq!(runtime.wait(responder).await, Ok(AgentRunPhase::Error));

    let observed = model.observed().await;
    let results = results_for(
        &observed,
        &["early-wait", "repeat-wait", "request", "reply-wait"],
    );
    let [
        ("early-wait", true, error),
        ("repeat-wait", true, _),
        ("request", false, _),
        ("reply-wait", false, reply),
    ] = results.as_slice()
    else {
        panic!("expected two refusals and two successful results in call order: {results:?}");
    };
    assert!(
        error.contains(&format!("Call {send} before wait")),
        "{error}"
    );
    assert!(reply.contains("I am ready"), "{reply}");
}

#[tokio::test]
async fn wait_before_send_does_not_block_request() {
    wait_send_wait("send", false).await;
}

#[tokio::test]
async fn wait_before_send_message_does_not_block_request() {
    // The compatibility alias is offered only to the Orchestrator.
    wait_send_wait("send_message", true).await;
}

#[tokio::test]
async fn wait_before_answer_does_not_block_child() {
    let bus = Arc::new(EventBus::new(128));
    let mut events = bus.subscribe();
    let storage = ReviewStorage::new();
    let model = Arc::new(ScriptedModel::new([]));
    let parent_gate = Arc::new(Notify::new());
    model.gate_key("PARENT", parent_gate.clone()).await;
    model.gate_key("CHILD", Arc::new(Notify::new())).await;
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone());
    storage.attach(&runtime);
    let parent =
        runtime.delegate_background(Role::Orchestrator, "PARENT".into(), RunConfig::default());
    runtime.bind_thread_root("thread", parent).unwrap();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    let question = runtime
        .request_user_question(child, "Which option?".into(), vec![], true)
        .unwrap();

    // Observe the question before waiting; an unread question would wake the
    // parent's wait without anyone answering it.
    model
        .add_keyed(
            "PARENT",
            [
                Ok(tool_response(
                    "questions",
                    "subagent_questions",
                    json!({"run_id": child.to_string()}),
                )),
                Ok(tool_responses([
                    ("early-wait", "wait", json!({})),
                    (
                        "answer",
                        "answer_subagent_question",
                        json!({"group_id": question.group_id, "answers": [{"question_id": question.id, "answer": "Use A"}]}),
                    ),
                ])),
                Ok(tool_response("finish", "finish", json!({"result": "done"}))),
            ],
        )
        .await;
    parent_gate.notify_one();
    loop {
        if let EventKind::Tool(ToolEvent::ToolCompleted {
            call_id, is_error, ..
        }) = events.recv().await.unwrap().kind
            && call_id == "questions"
        {
            assert!(!is_error);
            break;
        }
    }
    parent_gate.notify_one();
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                waiting:
                    Some(WaitingCause::WaitTool {
                        call_id: Some(id), ..
                    }),
                ..
            }) if id == "early-wait" => panic!("wait parked before answer_subagent_question"),
            EventKind::Tool(ToolEvent::ToolCompleted {
                call_id, is_error, ..
            }) if call_id == "answer" => {
                assert!(!is_error);
                break;
            }
            _ => {}
        }
    }
    let answered = runtime.user_question(&question.id).unwrap().unwrap();
    assert_eq!(answered.answer.as_deref(), Some("Use A"));
    parent_gate.notify_one();
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    runtime.cancel(child).unwrap();
    assert_eq!(runtime.wait(child).await, Ok(AgentRunPhase::Error));
    let observed = model.observed().await;
    let results = results_for(&observed, &["early-wait", "answer"]);
    let [("early-wait", true, error), ("answer", false, _)] = results.as_slice() else {
        panic!("expected wait to fail and the answer to succeed: {results:?}");
    };
    assert!(
        error.contains("Call answer_subagent_question before wait"),
        "{error}"
    );
}

#[tokio::test]
async fn wait_ignores_invalid_send_and_send_after_finish() {
    let bus = Arc::new(EventBus::new(128));
    let mut events = bus.subscribe();
    let model = Arc::new(ScriptedModel::new([Ok(tool_responses([
        ("wait", "wait", json!({})),
        ("invalid", "send", json!({"run_id": "run-2"})),
        ("finish", "finish", json!({"result": "done"})),
        (
            "too-late",
            "send",
            json!({"run_id": "run-2", "message": "late"}),
        ),
    ]))]));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_sequential_run_ids();
    let root = runtime.delegate_background(Role::Orchestrator, "ROOT".into(), RunConfig::default());
    assert_eq!(runtime.wait(root).await, Ok(AgentRunPhase::Done));

    let completions: Vec<_> = events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Tool(ToolEvent::ToolCompleted {
                call_id, is_error, ..
            }) => Some((call_id, is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        completions,
        [("wait".into(), false), ("invalid".into(), true)]
    );
}
