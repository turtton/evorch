//! The loop's side of the run's merge-verification record (`escalation_review::run_verification`):
//! thin calls at the three places a direct tool call enters, completes or is rejected.

use std::time::Instant;

use tools::ToolResult;

use super::LoopState;
use crate::escalation_review::Candidate;

impl LoopState {
    /// A batch of direct calls (ID, tool name) is about to run.
    pub(super) fn verification_dispatch<'a>(
        &self,
        calls: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) {
        if let Some(runtime) = self.runtime() {
            runtime
                .shared
                .run_verifications
                .dispatch(self.task.run_id, calls);
        }
    }

    /// A direct call's result was prepared for the agent.
    pub(super) fn verification_settle(
        &self,
        name: &str,
        id: &str,
        candidate: Option<Candidate>,
        result: &ToolResult,
    ) {
        if let Some(runtime) = self.runtime() {
            runtime.shared.run_verifications.settle(
                self.task.run_id,
                name,
                id,
                candidate,
                result,
                Instant::now(),
            );
        }
    }

    /// The Claude Agent SDK rejected the response's calls; none of them ran.
    pub(super) fn verification_reject_batch(&self) {
        if let Some(runtime) = self.runtime() {
            runtime
                .shared
                .run_verifications
                .reject_batch(self.task.run_id);
        }
    }
}
