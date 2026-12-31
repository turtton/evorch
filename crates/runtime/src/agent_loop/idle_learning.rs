//! The learning deadline of a conversation root that finished its turn.
//!
//! When the root has waited for its next input for [`IDLE_DEBOUNCE`] with nothing running
//! below it, its conversation is offered to learning once. It shares the wait loop and the
//! injected clock with idle compaction but not its state: whether compaction is enabled
//! or has a reservation decides nothing here, and no timer outlives the wait.
//!
//! This module only decides *when*. The request runs on its own task
//! (`learning_boundary`), so the loop never waits for storage or a provider.
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::watch;

use super::LoopState;
use crate::AgentRuntime;
use crate::RunId;
use crate::idle_compaction::IdleClock;
use crate::learning_boundary::{
    BoundaryCancelToken, BoundaryRequest, BoundaryTrigger, DescendantState, IDLE_DEBOUNCE,
};

pub(super) enum LearningIdleEvent {
    /// The debounce has passed on the injected clock.
    Due,
    /// Some run changed state; the root's descendants may have too.
    Descendants,
}

pub(super) struct LearningIdle {
    clock: Arc<dyn IdleClock>,
    turns: watch::Receiver<u64>,
    root: RunId,
    thread_id: String,
    /// The descendants as last seen; a change while counting restarts the count.
    seen: Option<DescendantState>,
    sleep: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    /// One request per idle period, whatever became of it.
    fired: bool,
    request: Option<Arc<BoundaryCancelToken>>,
}

impl Drop for LearningIdle {
    /// New input (or the end of the run) ends the idle period: a request that is still
    /// waiting is withdrawn, one that was admitted is unaffected.
    fn drop(&mut self) {
        if let Some(request) = self.request.take() {
            request.cancel();
        }
    }
}

impl LearningIdle {
    async fn next(&mut self) -> LearningIdleEvent {
        let sleep = &mut self.sleep;
        let turns = &mut self.turns;
        tokio::select! {
            biased;
            () = async {
                match sleep.as_mut() {
                    Some(sleep) => sleep.await,
                    None => std::future::pending().await,
                }
            } => LearningIdleEvent::Due,
            changed = turns.changed() => {
                if changed.is_err() {
                    std::future::pending::<()>().await;
                }
                LearningIdleEvent::Descendants
            }
        }
    }

    /// Counts from now when nothing below the root is busy and starts over when a
    /// descendant did anything since the count began. A busy descendant stops the count.
    fn evaluate(&mut self, runtime: &AgentRuntime) {
        if self.fired {
            self.sleep = None;
            return;
        }
        let state = runtime.boundary_descendants(self.root);
        if state.busy {
            self.sleep = None;
            self.seen = Some(state);
            return;
        }
        if self.sleep.is_some() && self.seen.as_ref() == Some(&state) {
            return;
        }
        self.seen = Some(state);
        self.sleep = Some(
            self.clock
                .sleep_until(self.clock.monotonic() + IDLE_DEBOUNCE),
        );
    }
}

pub(super) async fn next_event(idle: &mut Option<LearningIdle>) -> LearningIdleEvent {
    match idle {
        Some(idle) => idle.next().await,
        None => std::future::pending().await,
    }
}

/// Whether a run of this shape is learned from while it stays idle: a root conversation
/// that is neither a learning job nor an intake.
fn learns_while_idle(config: &crate::RunConfig, parent: Option<RunId>) -> bool {
    config.conversation
        && config.interactive
        && parent.is_none()
        && !config.learning_internal
        && !config.purpose.is_intake()
}

impl LoopState {
    /// Starts the learning deadline of a turn that just completed, when this run can have one.
    pub(super) fn begin_learning_idle(&self) -> Option<LearningIdle> {
        if !learns_while_idle(&self.task.config, self.task.parent) {
            return None;
        }
        let runtime = self.runtime()?;
        let enabled = runtime
            .shared
            .self_improvement
            .get()
            .is_some_and(|settings| {
                settings.policy.collect_lessons && settings.policy.auto_on_boundaries
            });
        if !enabled || runtime.shared.learning.get().is_none() {
            return None;
        }
        let thread_id = runtime.thread_of_live_run(self.task.run_id)?;
        // Subscribe before the first read: a change in between would otherwise be lost.
        let turns = runtime.shared.turn_version.subscribe();
        let mut idle = LearningIdle {
            clock: runtime.idle_clock(),
            turns,
            root: self.task.run_id,
            thread_id,
            seen: None,
            sleep: None,
            fired: false,
            request: None,
        };
        idle.evaluate(&runtime);
        Some(idle)
    }

    /// A run somewhere changed state: look at the descendants again.
    pub(super) fn learning_idle_changed(&self, idle: &mut LearningIdle) {
        if let Some(runtime) = self.runtime() {
            idle.evaluate(&runtime);
        }
    }

    /// The debounce passed: ask for learning, unless the run must attend to something
    /// first or something below it is busy again.
    pub(super) fn learning_idle_due(
        &self,
        idle: &mut LearningIdle,
        quiesce: &watch::Receiver<u64>,
        deliveries: &watch::Receiver<u64>,
        answers: &watch::Receiver<u64>,
    ) {
        idle.sleep = None;
        if idle.fired {
            return;
        }
        let Some(runtime) = self.runtime() else {
            return;
        };
        if runtime.boundary_descendants(idle.root).busy {
            idle.evaluate(&runtime);
            return;
        }
        idle.fired = true;
        if self.idle_attention_pending(quiesce, deliveries, answers)
            || runtime.thread_of_live_run(idle.root).as_deref() != Some(idle.thread_id.as_str())
        {
            return;
        }
        if let Some(handle) = runtime.request_boundary_learning(BoundaryRequest {
            root: idle.root,
            thread_id: idle.thread_id.clone(),
            trigger: BoundaryTrigger::Idle,
        }) {
            idle.request = Some(handle.cancel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RunConfig, RunPurpose};

    #[test]
    fn a_github_intake_is_not_learned_from_while_idle() {
        let conversation = RunConfig {
            conversation: true,
            interactive: true,
            ..Default::default()
        };
        assert!(learns_while_idle(&conversation, None));
        assert!(!learns_while_idle(
            &crate::github_intake::tests::github_config(),
            None
        ));
        assert!(!learns_while_idle(
            &RunConfig {
                purpose: RunPurpose::DiscordIntake {
                    generation: config::IntakeGeneration::new(1, 1),
                },
                ..conversation
            },
            None
        ));
    }
}
