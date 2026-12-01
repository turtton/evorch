use super::*;
use crate::{AgentRunPhase, Role, RunConfig};
use providers::{Message, Role as MessageRole};
use serde_json::json;

#[derive(Clone, Copy)]
enum Waiting {
    Tool,
    Delegates,
    Restored,
}

async fn check(waiting: Waiting, revoke: bool) {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("replay-wait-exit.db", false).await;
    let (cancel, cancel_rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    state.transition(AgentRunPhase::Running, None).unwrap();
    let parent = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(parent).unwrap().publication();
    let incarnation = state.task.publication.incarnation();
    if revoke {
        runtime
            .shared
            .quiesce
            .update(
                parent,
                &incarnation,
                runtime.shared.run_store.get(),
                |intent| intent.revoke_replay(),
            )
            .unwrap();
    }
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "healthy child", RunConfig::default())
        .unwrap();
    let child_incarnation = runtime
        .execution_snapshot(child)
        .unwrap()
        .publication()
        .incarnation();
    let mut changes = runtime.shared.quiesce.subscribe();
    // This current-thread test does not yield between spawn and the request:
    // the real child parks at its initial safe point, before its provider call.
    runtime.request_quiesce();
    while !runtime
        .shared
        .quiesce
        .acknowledged(child, &child_incarnation)
    {
        assert!(
            !matches!(
                runtime.quiesce_state(),
                crate::quiesce::QuiesceState::Failed { .. }
            ),
            "healthy child could not park"
        );
        changes.changed().await.unwrap();
    }
    let tool = if matches!(waiting, Waiting::Delegates) {
        state.delegate_wait_calls = vec![crate::quiesce::DelegateWaitCall {
            tool_call_id: "parked-call".into(),
            child,
        }];
        "delegate"
    } else {
        "wait"
    };
    state.meta_call_id = Some("parked-call".into());
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "parked-call".into(),
            name: tool.into(),
            input: if matches!(waiting, Waiting::Delegates) {
                json!({"role":"worker","task":"healthy child"})
            } else {
                json!({"run_id":child.to_string()})
            },
        }],
    });
    assert!(
        state.pending_waits().is_ok(),
        "parent wait was not checkpointable"
    );
    if matches!(waiting, Waiting::Restored) {
        state.recovery_waits = state.pending_waits().unwrap();
    }
    let expected_outcome = {
        let wait = async {
            match waiting {
                Waiting::Delegates => {
                    let results =
                        crate::meta::wait_delegates(&mut state, &runtime, vec![Ok(child)]).await;
                    results.len() == 1
                        && results.iter().all(|result| {
                            result.ends_run_loop() == revoke && result.result.is_error != revoke
                        })
                }
                Waiting::Tool => {
                    let result = crate::meta::dispatch(
                        &mut state,
                        "wait",
                        json!({"run_id":child.to_string()}),
                    )
                    .await;
                    !matches!(result.terminal, crate::meta::Terminal::Continue)
                        && !result.result.is_error
                }
                Waiting::Restored => !state.resume_recovery_waits().await,
            }
        };
        tokio::pin!(wait);
        if revoke {
            // Once the child is demonstrably parked, revocation can unwind the
            // parent without waiting for any external event.
            matches!(futures_util::poll!(&mut wait), std::task::Poll::Ready(true))
        } else {
            assert!(
                futures_util::poll!(&mut wait).is_pending()
                    && runtime.shared.quiesce.acknowledged(parent, &incarnation),
                "parent did not park at the safe point"
            );
            cancel.send_replace(crate::RunInterrupt::Cancel);
            wait.await
        }
    };
    let child_untouched = runtime
        .shared
        .quiesce
        .acknowledged(child, &child_incarnation)
        && runtime.validate_run_mutation(child).is_ok();
    let parent_phase = state.phase();
    let retired = state.clean_retired;
    if child_untouched {
        runtime.cancel(child).unwrap();
    }
    let _ = runtime.wait(child).await;
    let _ = runtime.cancel(parent);
    let expected_phase = if revoke {
        AgentRunPhase::Error
    } else {
        AgentRunPhase::Running
    };
    assert!(
        parent_phase == expected_phase && !retired,
        "revocation ends the parent; an explicit interrupt leaves the wait result to the caller"
    );
    assert!(
        expected_outcome,
        "revocation and cancellation must produce distinct wait outcomes"
    );
    assert!(
        child_untouched == revoke,
        "foreground child lifetime did not follow the type of parent exit"
    );
}

#[tokio::test]
async fn revoked_parent_leaves_wait_tool_without_cancelling_parked_child() {
    check(Waiting::Tool, true).await;
}

#[tokio::test]
async fn revoked_parent_leaves_foreground_wave_without_cancelling_parked_child() {
    check(Waiting::Delegates, true).await;
}

#[tokio::test]
async fn revoked_parent_leaves_restored_wait_without_cancelling_parked_child() {
    check(Waiting::Restored, true).await;
}

#[tokio::test]
async fn cancelling_a_parked_foreground_wave_still_drains_the_child() {
    check(Waiting::Delegates, false).await;
}
