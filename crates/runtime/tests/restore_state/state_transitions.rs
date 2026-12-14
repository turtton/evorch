use crate::support;

use std::sync::Arc;

use agents::Role;
use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent};
use providers::FinishReason;
use runtime::{AgentRuntime, RunConfig, RuntimeError};
use sandbox::DirectSandbox;
use tools::ToolExecutor;

use support::{ScriptedModel, collect_events, drain_events, text_response};

fn runtime_with(model: ScriptedModel) -> (AgentRuntime, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(64));
    let executor = Arc::new(ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
    ));
    (
        AgentRuntime::new(Arc::clone(&bus), executor, Arc::new(model)),
        bus,
    )
}

#[tokio::test]
async fn run_emits_pending_running_done_in_order() {
    // Given
    let (runtime, bus) = runtime_with(ScriptedModel::new([Ok(text_response(
        "done",
        FinishReason::Stop,
    ))]));
    let mut events = bus.subscribe();

    // When
    let run_id =
        runtime.delegate_background(Role::Worker, "work".to_string(), RunConfig::default());
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Done));
    let events = drain_events(&mut events).await;

    // Then
    let lifecycle: Vec<&LifecycleEvent> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Lifecycle(
                LifecycleEvent::RunProgress { .. } | LifecycleEvent::TaskPromptPublished { .. },
            ) => None,
            EventKind::Lifecycle(event) => Some(event),
            EventKind::Message(_)
            | EventKind::Ledger(_)
            | EventKind::Tool(_)
            | EventKind::Usage(_)
            | EventKind::Provider(_)
            | EventKind::Fault(_)
            | EventKind::AgentMessage(_)
            | EventKind::Compaction(_)
            | EventKind::Orchestrator(_)
            | EventKind::Diagnostic(_)
            | EventKind::ConversationPlan(_)
            | EventKind::ReminderChanged { .. }
            | EventKind::PullRequest(_) => None,
        })
        .collect();
    assert!(matches!(
        lifecycle[0],
        LifecycleEvent::AgentRunStarted { .. }
    ));
    assert!(matches!(
        lifecycle[1],
        LifecycleEvent::AgentRunStateChanged {
            from: AgentRunPhase::Pending,
            to: AgentRunPhase::Pending,
            ..
        }
    ));
    assert!(
        matches!(lifecycle[2], LifecycleEvent::BackgroundTaskStarted { task_id } if task_id == &run_id.to_string())
    );
    assert!(matches!(
        lifecycle[3],
        LifecycleEvent::AgentRunStateChanged {
            from: AgentRunPhase::Pending,
            to: AgentRunPhase::Running,
            reason: None,
            ..
        }
    ));
    assert!(matches!(
        lifecycle[4],
        LifecycleEvent::AgentRunStateChanged {
            from: AgentRunPhase::Running,
            to: AgentRunPhase::Done,
            reason: None,
            ..
        }
    ));
}

#[tokio::test]
async fn model_error_transitions_run_to_error_with_reason() {
    // Given
    let error = RuntimeError::Model {
        reason: "offline".to_string(),
    };
    let (runtime, bus) = runtime_with(ScriptedModel::new([Err(error)]));
    let mut events = bus.subscribe();

    // When
    let run_id =
        runtime.delegate_background(Role::Explorer, "inspect".to_string(), RunConfig::default());
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Error));
    let events = drain_events(&mut events).await;

    // Then
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id: event_run_id,
            to: AgentRunPhase::Error,
            reason: Some(reason),
            ..
        }) if event_run_id == &run_id.to_string() && reason.contains("offline")
    )));
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        EventKind::Lifecycle(LifecycleEvent::BackgroundTaskCompleted { .. })
    )));
}

// Given: a Cursor response whose final text is a serialized call (the provider's failed-stop
// finish) / When: the run ends / Then: Error with a reason the parent and GUI show
#[tokio::test]
async fn cursor_serialized_call_stop_ends_the_run_in_error() {
    let text = "call:default_api:read{limit:400}";
    let (runtime, bus) = runtime_with(ScriptedModel::new([Ok(text_response(
        text,
        FinishReason::Other(providers::provider::cursor::SERIALIZED_CALL_FINISH_REASON.into()),
    ))]));
    let mut events = bus.subscribe();

    let run_id =
        runtime.delegate_background(Role::Worker, "write".to_string(), RunConfig::default());
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Error));
    let events = drain_events(&mut events).await;

    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id: event_run_id,
            to: AgentRunPhase::Error,
            reason: Some(reason),
            ..
        }) if event_run_id == &run_id.to_string()
            && reason.starts_with("model stopped: ")
            && reason.contains("tool call as text")
    )));
    assert!(!events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            to: AgentRunPhase::Done,
            ..
        })
    )));
}

// Given: the same text from a backend that finishes normally / Then: the loop never scans text
#[tokio::test]
async fn serialized_call_text_from_other_backends_still_completes() {
    let (runtime, _bus) = runtime_with(ScriptedModel::new([Ok(text_response(
        "call:default_api:read{limit:400}",
        FinishReason::Stop,
    ))]));

    let run_id =
        runtime.delegate_background(Role::Worker, "write".to_string(), RunConfig::default());
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Done));
}

#[tokio::test]
async fn interactive_run_waits_for_message_then_completes() {
    let review_storage = support::ReviewStorage::new();
    // Given
    let (runtime, bus) = runtime_with(ScriptedModel::new([
        Ok(text_response("question", FinishReason::Stop)),
        Ok(text_response("answer", FinishReason::Stop)),
    ]));
    let mut events = bus.subscribe();
    let config = RunConfig {
        interactive: true,
        ..RunConfig::default()
    };

    // When
    let run_id = runtime.delegate_background(Role::Reviewer, "review".to_string(), config);
    let mut observed_waiting = false;
    while !observed_waiting {
        let event = support::collect_events(&mut events, 1).await.remove(0);
        observed_waiting = matches!(
            event.kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Waiting,
                ..
            })
        );
    }
    review_storage.attach(&runtime);
    assert_eq!(runtime.send_message(run_id, "continue".to_string()), Ok(()));

    // Then
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Done));
    let inspection = runtime.inspect_agent(run_id).expect("run exists");
    assert_eq!(inspection.message_count, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_message_after_terminal_is_rejected() {
    for _ in 0..5 {
        // Given: an interactive run cancelled after reaching Waiting.
        let (runtime, bus) = runtime_with(ScriptedModel::new([Ok(text_response(
            "question",
            FinishReason::Stop,
        ))]));
        let mut events = bus.subscribe();
        let run_id = runtime.delegate_background(
            Role::Worker,
            "work".to_string(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..RunConfig::default()
            },
        );
        loop {
            let event = collect_events(&mut events, 1).await.remove(0);
            if matches!(
                event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to: AgentRunPhase::Waiting,
                    ..
                })
            ) {
                break;
            }
        }
        assert_eq!(runtime.cancel(run_id), Ok(()));
        assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Error));

        // When
        let result = runtime.send_message(run_id, "too late".to_string());

        // Then
        assert_eq!(
            result,
            Err(RuntimeError::RunTerminated {
                run_id: run_id.to_string(),
            })
        );
    }
}

#[tokio::test]
async fn interactive_keep_alive_run_waits_again_after_resume() {
    let review_storage = support::ReviewStorage::new();
    // Given
    let (runtime, bus) = runtime_with(ScriptedModel::new([
        Ok(text_response("question", FinishReason::Stop)),
        Ok(text_response("answer", FinishReason::Stop)),
        Ok(text_response("follow-up", FinishReason::Stop)),
    ]));
    let mut events = bus.subscribe();
    let config = RunConfig {
        interactive: true,
        keep_alive: true,
        ..RunConfig::default()
    };

    // When
    let run_id = runtime.delegate_background(Role::Reviewer, "review".to_string(), config);

    // Then: every Stop waits again, including after two resumes.
    for expected in [
        AgentRunPhase::Pending,
        AgentRunPhase::Running,
        AgentRunPhase::Waiting,
        AgentRunPhase::Running,
        AgentRunPhase::Waiting,
        AgentRunPhase::Running,
        AgentRunPhase::Waiting,
    ] {
        loop {
            let event = collect_events(&mut events, 1).await.remove(0);
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id: event_run_id,
                to,
                ..
            }) = event.kind
            {
                assert_eq!(event_run_id, run_id.to_string());
                assert_eq!(to, expected);
                break;
            }
        }
        if expected == AgentRunPhase::Waiting {
            let inspection = runtime.inspect_agent(run_id).expect("run exists");
            assert_eq!(inspection.phase, AgentRunPhase::Waiting);
            if inspection.message_count < 6 {
                review_storage.attach(&runtime);
                assert_eq!(runtime.send_message(run_id, "continue".to_string()), Ok(()));
            }
        }
    }
    assert_eq!(runtime.cancel(run_id), Ok(()));
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Error));
}
