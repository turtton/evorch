//! The non-human recovery allowance at the restore entries (ADR 0048): what a restore of its
//! user gives back in the write that admits it, and the entries that refuse on a used allowance
//! before anything of their input is recorded.

use super::resume::wait_for_waiting;
use super::sdk_finished::{fixture_with, save_pins, saved, sdk_answered};
use super::stop_confirmation::host_services;
use super::*;
use crate::sdk_entry::{SPENT_LANE, UnattendedEntry, unattended_refusal};
use crate::sdk_finished::Basis;
use providers::provider::claude_agent_sdk::pending_of;

/// A model whose requests succeed until told to fail, so that no later turn completes.
#[derive(Default)]
struct FailsWhenTold {
    fail: AtomicBool,
}

#[async_trait::async_trait]
impl AgentModel for FailsWhenTold {
    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(RuntimeError::Sandbox {
                detail: "the model is unavailable".into(),
            });
        }
        CompletingModel
            .complete(context, role, messages, tools)
            .await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
}

fn use_allowance(fixture: &Fixture, run: RunId) {
    let (mut record, mut descriptor) = saved(fixture, run);
    descriptor.sdk_unattended_boundary = true;
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

fn used(fixture: &Fixture, run: RunId) -> bool {
    saved(fixture, run).1.sdk_unattended_boundary
}

// Given: a finished root with a used allowance
// When: its user sends it a message and the turn that follows fails
// Then: the allowance was given back by the message itself: neither what admitted the run nor
//       the run's own later snapshot holds it
#[tokio::test]
async fn the_users_message_gives_the_allowance_back_when_it_is_admitted() {
    let model = Arc::new(FailsWhenTold::default());
    let fixture = Fixture::with_model(model.clone());
    let run = fixture.terminal().await;
    use_allowance(&fixture, run);
    model.fail.store(true, Ordering::SeqCst);

    fixture
        .runtime
        .continue_goal(run, "again".into(), RunConfig::default())
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Error
    );

    assert!(!used(&fixture, run));
}

// Given: a finished root with a used allowance
// When: a Continue (with or without the mark of its user's confirmation) or a runtime wake
//       restores it, and it is stopped while waiting for input
// Then: the allowance stays used, both as admitted and as the run saves it
#[tokio::test]
async fn a_restore_with_no_new_input_gives_nothing_back() {
    for confirming in [false, true] {
        let fixture = Fixture::new();
        let runtime = &fixture.runtime;
        let run = fixture.terminal().await;
        use_allowance(&fixture, run);

        let mut observation = runtime.observe_chat_resume(run);
        if confirming {
            observation = observation.confirming_stop();
        }
        runtime
            .resume_chat_observed(run, RunConfig::default(), observation)
            .unwrap();
        wait_for_waiting(runtime, run).await;
        assert!(used(&fixture, run), "confirming {confirming}: as admitted");

        runtime.stop(run, StopScope::SelfOnly).unwrap();
        runtime.wait(run).await.unwrap();
        assert!(used(&fixture, run), "confirming {confirming}: as saved");
    }
}

// Given: a finished child and a finished root with a used allowance, whose SDK sessions are gone
// When: the child is continued by its parent's send or asked about, and the root is continued by
//       a lane input or by its user's message
// Then: the child and the lane input are refused with their reason before anything is recorded;
//       the user's message is planned as before
#[tokio::test]
async fn a_used_allowance_refuses_a_parents_send_and_a_lane_input_before_recording_them() {
    host_services();
    let (fixture, _) = fixture_with(|_, _| true);
    let runtime = &fixture.runtime;
    let run = fixture.terminal().await;
    let child = runtime
        .spawn_reserved(
            runtime.reserve_run_id(),
            Some(run),
            Role::Worker,
            "child",
            RunConfig::default(),
        )
        .unwrap();
    runtime.wait(child).await.unwrap();
    for target in [run, child] {
        save_pins(&fixture, target, sdk_answered());
        use_allowance(&fixture, target);
    }
    let store = runtime.shared.run_store.get().unwrap();
    let restored = |target: RunId| {
        let bundle = store.restore_bundle(target).unwrap().unwrap();
        crate::restore::RestoredState::for_conversation_bundle(&bundle).unwrap()
    };
    let parent_refusal = unattended_refusal(&child.to_string(), UnattendedEntry::ParentSend);
    let reason_of = |error: RuntimeError| match error {
        RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::UnsupportedConfig(reason),
            ..
        } => reason,
        other => panic!("unexpected refusal: {other:?}"),
    };

    let (record, descriptor) = saved(&fixture, child);
    let refused = runtime
        .finished_child_plan(
            Basis::Input,
            &record,
            &descriptor,
            &restored(child),
            "msg-1",
            "carry on",
        )
        .unwrap_err();
    assert_eq!(reason_of(refused), parent_refusal);
    assert_eq!(pending_of(&child.to_string()).unwrap(), None);
    assert_eq!(
        runtime.continuation_availability(run, child),
        Err(parent_refusal)
    );

    let (record, descriptor) = saved(&fixture, run);
    let refused = runtime
        .finished_plan(
            Basis::Lane,
            false,
            &record,
            &descriptor,
            &restored(run),
            None,
        )
        .unwrap_err();
    assert_eq!(reason_of(refused), SPENT_LANE);
    assert_eq!(pending_of(&run.to_string()).unwrap(), None);

    runtime
        .finished_plan(
            Basis::Input,
            false,
            &record,
            &descriptor,
            &restored(run),
            Some(super::super::finished::Accepted {
                prompt_id: "prompt-again",
                text: "again",
            }),
        )
        .unwrap();
    assert!(pending_of(&run.to_string()).unwrap().is_some());
}

// Given: a run with a used allowance, restored with no new input and waiting
// When: a host notice starts a turn that the model ends, and the host captures that end or
//       cannot
// Then: only the captured completed turn gives the allowance back
#[tokio::test]
async fn only_a_captured_completed_turn_gives_the_allowance_back() {
    for captured in [true, false] {
        let fixture = Fixture::new();
        let runtime = &fixture.runtime;
        let run = fixture.terminal().await;
        use_allowance(&fixture, run);
        runtime.resume_chat(run, RunConfig::default()).unwrap();
        wait_for_waiting(runtime, run).await;
        if !captured {
            rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3"))
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER reject_reference BEFORE INSERT ON assistant_references \
                     BEGIN SELECT RAISE(ABORT, 'reference rejected'); END;",
                )
                .unwrap();
        }

        let mut events = runtime.shared.bus.subscribe();
        runtime.deliver_notice(run, "a host notice").unwrap();
        let ended = loop {
            let event = events.recv().await.unwrap();
            if let event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to, .. },
            ) = &event.kind
                && *run_id == run.to_string()
                && matches!(to, AgentRunPhase::Waiting | AgentRunPhase::Error)
            {
                break *to;
            }
        };

        let expected = if captured {
            AgentRunPhase::Waiting
        } else {
            AgentRunPhase::Error
        };
        assert_eq!(ended, expected);
        assert_eq!(used(&fixture, run), !captured, "captured {captured}");
        if captured {
            runtime.stop(run, StopScope::SelfOnly).unwrap();
            runtime.wait(run).await.unwrap();
        }
    }
}
