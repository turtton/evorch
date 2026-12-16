use super::*;
use crate::restore::RestoredState;

#[tokio::test]
async fn restored_delivery_panic_seals_followup_before_error() {
    let fixture = fixture(true);
    fixture.wait_running().await;
    fixture.entered.notified().await;
    fixture
        .runtime
        .stop(fixture.run, crate::StopScope::Subtree)
        .unwrap();
    fixture.runtime.wait(fixture.run).await.unwrap();
    let runtime = &fixture.runtime;
    let trigger = AgentMessage {
        message_id: "restore-panic".into(),
        sender_run_id: fixture.run.to_string(),
        recipient_run_id: fixture.run.to_string(),
        kind: AgentMessageKind::Send,
        content: "internal trigger".into(),
        reply_to: None,
    };
    let store = runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(fixture.run).unwrap().unwrap();
    let restored = RestoredState::for_conversation_bundle(&bundle).unwrap();
    let scratch_key = runtime.scratch_key(fixture.run);
    {
        let mut intents = runtime.shared.spawn_intents.lock().unwrap();
        // An explicit restored registration starts a new execution.
        intents.remove(&fixture.run);
        let mut admissions = runtime.shared.admissions.lock().unwrap();
        let execution =
            AgentRuntime::prepare_restored_execution(fixture.run, None, &intents).unwrap();
        AgentRuntime::install_restored_execution(
            fixture.run,
            None,
            &mut intents,
            &mut admissions,
            &execution,
        );
        runtime
            .register_restored(
                &mut lock_runs(&runtime.shared.runs),
                scratch_key,
                &intents,
                execution,
                (
                    fixture.run,
                    None,
                    Role::Worker,
                    RunConfig {
                        interactive: true,
                        keep_alive: true,
                        ..Default::default()
                    },
                    fixture.run,
                ),
                restored,
                &trigger,
                None,
                false,
            )
            .unwrap();
    }
    runtime
        .send_internal_message(fixture.run, "resume provider".into())
        .unwrap();
    fixture.entered.notified().await;
    runtime
        .send_user_input(
            fixture.run,
            "followup".into(),
            Some("restored-followup".into()),
        )
        .unwrap();
    assert_eq!(
        fixture.receipt("restored-followup").unwrap().status,
        HostInputStatus::Accepted
    );
    fixture.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if fixture.phase() == AgentRunPhase::Error {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(runtime.entry(fixture.run).unwrap().user_inbox.sealed());
    assert_eq!(
        fixture.receipt("restored-followup").unwrap().status,
        HostInputStatus::Unknown
    );
}

#[tokio::test]
async fn current_admission_generation_outlives_old_terminal_entry() {
    let fixture = fixture(false);
    fixture.wait_running().await;
    fixture
        .runtime
        .stop(fixture.run, crate::StopScope::Subtree)
        .unwrap();
    fixture.runtime.wait(fixture.run).await.unwrap();
    assert!(!fixture.runtime.host_input_run_is_live(fixture.run));
    {
        let mut intents = fixture.runtime.shared.spawn_intents.lock().unwrap();
        intents.remove(&fixture.run);
    }
    fixture.runtime.reserve_admission(fixture.run, None);
    assert!(fixture.runtime.host_input_run_is_live(fixture.run));
}

// Given: a restored run whose saved history ends in the pair of an SDK rejection that was not
//        continued, started with a trigger as a restart starts it
// When: it runs
// Then: it ends in an error naming the refusal (E0), the model is never asked, the trigger is not
//       added, and the terminal save keeps the history exactly as it was restored
#[tokio::test]
async fn a_restored_history_that_ends_in_an_sdk_rejection_is_not_run_again() {
    use futures_util::FutureExt;
    let mut fixture = fixture(false);
    fixture.wait_running().await;
    fixture.entered.notified().await;
    fixture
        .runtime
        .stop(fixture.run, crate::StopScope::Subtree)
        .unwrap();
    fixture.runtime.wait(fixture.run).await.unwrap();
    let runtime = &fixture.runtime;
    let trigger = AgentMessage {
        message_id: "restore-rejection".into(),
        sender_run_id: fixture.run.to_string(),
        recipient_run_id: fixture.run.to_string(),
        kind: AgentMessageKind::Send,
        content: "internal trigger".into(),
        reply_to: None,
    };
    let store = runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(fixture.run).unwrap().unwrap();
    let mut restored = RestoredState::for_conversation_bundle(&bundle).unwrap();
    let call = providers::Message {
        role: providers::Role::Assistant,
        content: vec![providers::ContentBlock::ToolUse {
            id: "toolu_rejected".into(),
            name: providers::SDK_UNAVAILABLE_TOOL.into(),
            input: serde_json::json!({"id": "1"}),
        }],
    };
    let mut history = vec![
        providers::Message {
            role: providers::Role::User,
            content: vec![providers::ContentBlock::Text {
                text: "first".into(),
            }],
        },
        call,
    ];
    history.extend(providers::provider::claude_agent_sdk::result_messages(&[
        providers::provider::claude_agent_sdk::HeldCall {
            call_id: "toolu_rejected".into(),
            content: "<tool_use_error>Error: No such tool available: GetTask</tool_use_error>"
                .into(),
            is_error: true,
        },
    ]));
    restored.messages = history.clone();
    restored.trigger = Some(crate::mailbox::QueuedMessage::explicit(trigger.clone()));
    assert!(crate::sdk_rejection::pending(
        &history,
        crate::sdk_rejection::Extent::Whole
    ));
    let scratch_key = runtime.scratch_key(fixture.run);
    {
        let mut intents = runtime.shared.spawn_intents.lock().unwrap();
        intents.remove(&fixture.run);
        let mut admissions = runtime.shared.admissions.lock().unwrap();
        let execution =
            AgentRuntime::prepare_restored_execution(fixture.run, None, &intents).unwrap();
        AgentRuntime::install_restored_execution(
            fixture.run,
            None,
            &mut intents,
            &mut admissions,
            &execution,
        );
        runtime
            .register_restored(
                &mut lock_runs(&runtime.shared.runs),
                scratch_key,
                &intents,
                execution,
                (
                    fixture.run,
                    None,
                    Role::Worker,
                    RunConfig {
                        interactive: true,
                        keep_alive: true,
                        ..Default::default()
                    },
                    fixture.run,
                ),
                restored,
                &trigger,
                None,
                false,
            )
            .unwrap();
    }
    let mut reason = None;
    while reason.is_none() {
        let event = fixture.events.recv().await.unwrap();
        if let event_bus::EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Error,
            reason: why,
            ..
        }) = event.kind
            && run_id == fixture.run.to_string()
        {
            reason = why;
        }
    }
    let reason = reason.unwrap();
    assert!(reason.contains("cannot be continued"), "{reason}");
    assert!(
        fixture.entered.notified().now_or_never().is_none(),
        "the model was asked"
    );
    let saved = store.restore_record(fixture.run).unwrap().unwrap();
    let saved: Vec<providers::Message> = serde_json::from_str(&saved.messages_json).unwrap();
    assert_eq!(saved, history, "the history is kept as it was restored");
}
