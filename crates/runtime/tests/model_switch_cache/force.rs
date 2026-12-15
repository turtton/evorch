#[path = "../../shared-test-support/manual_clock.rs"]
mod manual_clock;

use super::*;
use mock_openai::ResponseGate;
use runtime::quiesce::{LifecycleInterrupt, QuiesceState, RecoveryRecipe, ResumePolicy};
use std::{collections::BTreeMap, sync::mpsc, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForceAt {
    ManualCompaction,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ModelSwitch,
}

pub(super) struct HeldSummary {
    gate: ResponseGate,
    arrival: Option<mpsc::Receiver<()>>,
}

impl HeldSummary {
    pub(super) fn new() -> Self {
        let (gate, arrival) = ResponseGate::new();
        Self {
            gate,
            arrival: Some(arrival),
        }
    }

    pub(super) fn script(&self, model: &str) -> ScriptedResponse {
        ScriptedResponse::text_stream("summary", model, ["Prior work was read only."])
            .with_gate(self.gate.clone())
    }

    pub(super) async fn force_through_committed_safe_point(
        &mut self,
        runtime: &runtime::AgentRuntime,
        run: runtime::RunId,
    ) {
        let arrival = self.arrival.take().unwrap();
        tokio::task::spawn_blocking(move || arrival.recv())
            .await
            .unwrap()
            .unwrap();
        let recipes = BTreeMap::from([(
            run,
            RecoveryRecipe {
                settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                policy: ResumePolicy::CoreOwned,
                goal_id: None,
                lane: None,
                descriptor: None,
            },
        )]);
        let clock = manual_clock::ManualClock::pause().await;
        let attempt = runtime.begin_planned_restart_quiesce(&recipes).unwrap();
        runtime
            .begin_lifecycle_interrupt(
                &attempt,
                LifecycleInterrupt::Restart,
                tokio::time::Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        assert_ne!(runtime.quiesce_state(), QuiesceState::Checkpointed);
        // Release the real summary request while force is active, not after
        // cancelling. The loop must take the next normal, durable boundary.
        self.gate.release();
        runtime.wait_quiesced().await.unwrap();
        assert_eq!(runtime.quiesce_state(), QuiesceState::Checkpointed);
        runtime.cancel_restart_quiesce(&attempt).unwrap();
        drop(clock);
    }
}

impl Drop for HeldSummary {
    fn drop(&mut self) {
        self.gate.release();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn force_during_compaction_leaves_only_the_committed_compaction_boundary() {
    switch_preserves_current_note_and_new_prefix(
        false,
        Some(ForceAt::ManualCompaction),
        false,
        Presets::None,
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn force_during_role_switch_leaves_only_the_committed_switch_boundary() {
    switch_preserves_current_note_and_new_prefix(
        true,
        Some(ForceAt::ModelSwitch),
        false,
        Presets::None,
    )
    .await;
}
