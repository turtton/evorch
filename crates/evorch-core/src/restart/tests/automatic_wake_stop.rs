//! The Stop of a root that an automatic wake restarted and that failed again
//! (`StopExpectation::AutomaticWakeFailure`, #1863), around a restart: the existing Stop's rules
//! about the preparation and about the capture are the ones that apply, unchanged.
use super::finalization::transaction;
use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use workbench_host::commands::{HostCommand, HostEvent, RejectKind, StopExpectation};

/// Answers every call with a failure while `fail` is set, and with a plain answer after.
struct Failing(AtomicBool);

#[async_trait::async_trait]
impl runtime::AgentModel for Failing {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "automatic-wake-stop".into()
    }
    fn requires_admission(&self) -> bool {
        false
    }
    async fn admit(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        if self.0.load(Ordering::SeqCst) {
            return Err(RuntimeError::Model {
                reason: "injected failure".into(),
            });
        }
        Ok(providers::ChatResponse {
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "completed".into(),
                }],
            },
            usage: Default::default(),
            usage_reported: true,
            finish_reason: providers::FinishReason::Stop,
        })
    }
}

/// A chat root whose model call failed, marked as one an automatic wake started; the execution
/// the screen would show comes with it.
async fn failed_root(host: &BootstrappedHost, dir: &std::path::Path) -> (RunId, String) {
    let run = host
        .runtime
        .delegate_chat(
            "thread",
            runtime::Role::Orchestrator,
            "coordinate".into(),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                project_root: Some(dir.into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        host.runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Error
    );
    host.runtime.mark_automatic_wake_for_test(run);
    let execution = host
        .runtime
        .automatic_wake_failure(run)
        .expect("the failed root is marked");
    (run, execution)
}

/// The StopChat of the screen, through the host the coordinator stops for.
fn stop_chat(host: &BootstrappedHost, run: RunId, execution: &str) -> Vec<HostEvent> {
    let mut command = host.host.lock().unwrap();
    command
        .service_mut()
        .bind_goal_context("thread", "p", &run.to_string());
    command.submit_local(
        HostCommand::StopChat {
            thread_id: "thread".into(),
            expected_root: run.to_string(),
            expected: StopExpectation::AutomaticWakeFailure(execution.into()),
        },
        &workbench_host::provenance::local_desktop(),
    )
}

// Given: a failed root marked as restarted automatically, and a restart whose capture began
// When: the screen's Stop for it arrives
// Then: it is refused as the existing Stop is (StopUnconfirmed on Linux, Failed elsewhere), and
//       nothing changed: the mark stays, no Stop is latched, the restart is still capturing
#[tokio::test]
async fn a_stop_after_the_capture_began_is_refused_and_changes_nothing() {
    let model = Arc::new(Failing(AtomicBool::new(true)));
    let (dir, mut host) = boot_with_model(model).await;
    let core = RestartCoordinator::new(&host);
    let (run, execution) = failed_root(&host, dir.path()).await;
    let id = core.request_planned(BTreeMap::new()).unwrap();
    core.wait_sealed(id).await.unwrap();
    let tx = transaction(&host);
    core.start_finalization_without_target(id, &mut host, tx)
        .unwrap();
    assert_eq!(core.snapshot().phase, RestartPhase::Capturing);

    let events = stop_chat(&host, run, &execution);
    let expected = if cfg!(any(
        target_os = "linux",
        all(target_os = "macos", target_arch = "aarch64")
    )) {
        RejectKind::StopUnconfirmed
    } else {
        RejectKind::Failed
    };
    assert!(
        matches!(events.as_slice(), [HostEvent::ChatRejected { kind, .. }] if *kind == expected),
        "{events:?}"
    );
    assert_eq!(host.runtime.automatic_wake_failure(run), Some(execution));
    assert!(!host.runtime.graceful_stop_requested(run));
    assert_eq!(core.snapshot().phase, RestartPhase::Capturing);
    // The capture is not undone by the refusal; the same cleanup as the other Capturing tests.
    assert!(core.cancel(id).is_err());
}

// Given: a failed root marked as restarted automatically, and a restart waiting for its safe
//        point with a run queued behind it
// When: the Stop of another execution arrives, then the Stop of the one shown
// Then: the first is refused without touching the preparation; the second is accepted as any
//       Stop is, cancels the preparation (the queued run then runs) and clears the mark
#[tokio::test]
async fn a_stop_while_the_restart_prepares_is_refused_untouched_or_cancels_it() {
    let model = Arc::new(Failing(AtomicBool::new(true)));
    let (dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let (run, execution) = failed_root(&host, dir.path()).await;
    // The queued run must be able to finish once the preparation is cancelled.
    model.0.store(false, Ordering::SeqCst);
    // Held here, outside, so that the check below sees the preparation waiting.
    let producer = host.runtime.producer_gate().try_enter().unwrap();
    let (id, queued) = request_with_queued_run(&core).await;
    assert_eq!(core.snapshot().phase, RestartPhase::WaitingSafePoint);

    let events = stop_chat(&host, run, "another-execution");
    assert!(
        matches!(
            events.as_slice(),
            [HostEvent::ChatRejected {
                kind: RejectKind::StopTargetChanged,
                ..
            }]
        ),
        "{events:?}"
    );
    assert_eq!(core.snapshot().id, Some(id));
    assert_eq!(core.snapshot().phase, RestartPhase::WaitingSafePoint);
    assert_eq!(
        host.runtime.automatic_wake_failure(run),
        Some(execution.clone())
    );
    assert!(!host.runtime.graceful_stop_requested(run));

    let events = stop_chat(&host, run, &execution);
    assert!(
        matches!(events.as_slice(), [HostEvent::ChatStopped { run_id, .. }] if *run_id == run.to_string()),
        "{events:?}"
    );
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
    assert!(
        core.cancel(id).is_err(),
        "the Stop cancelled the preparation"
    );
    assert_eq!(host.runtime.automatic_wake_failure(run), None);
    assert!(host.runtime.graceful_stop_requested(run));
    drop(producer);
    assert_eq!(
        host.runtime.wait(queued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    host.shutdown().await.unwrap();
}
