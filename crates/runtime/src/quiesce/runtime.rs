use super::*;
use crate::{AgentRuntime, Role, RunConfig, RuntimeError};

pub(crate) fn error(reason: impl ToString) -> RuntimeError {
    RuntimeError::Model {
        reason: format!("durable intent: {}", reason.to_string()),
    }
}
impl AgentRuntime {
    pub fn quiesce_state(&self) -> QuiesceState {
        self.shared.quiesce.state()
    }
    /// Stop opening turns; never abort a provider/tool future. Dropping the waiter
    /// does not undo the request. Concurrent callers join the same transaction.
    pub fn request_quiesce(&self) {
        let _ = self.shared.quiesce.begin();
    }
    /// Only success permits the host to exit; no elapsed-time escape hatch.
    pub async fn wait_quiesced(&self) -> Result<(), RuntimeError> {
        // Observers may subscribe before a request (for example admission).
        // Authority-bearing restart waiters instead bind an existing attempt.
        let mut version = self.shared.quiesce.subscribe();
        loop {
            if self.complete_restart_safe_points()? {
                return Ok(());
            }
            version.changed().await.map_err(error)?;
        }
    }
    pub(crate) async fn wait_quiesced_generation(
        &self,
        generation: u64,
    ) -> Result<(), RuntimeError> {
        let mut version = self.shared.quiesce.subscribe();
        loop {
            {
                let inner = self.shared.quiesce.lock();
                if inner.generation != generation
                    || !inner.requested
                    || inner.cancelling
                    || inner.shutting_down
                {
                    return Err(error("stale restart waiter"));
                }
            }
            let complete = self.complete_restart_safe_points()?;
            if complete {
                let inner = self.shared.quiesce.lock();
                if inner.generation != generation
                    || !inner.requested
                    || inner.cancelling
                    || inner.shutting_down
                {
                    return Err(error("stale restart waiter"));
                }
                return Ok(());
            }
            version.changed().await.map_err(error)?;
        }
    }
    pub async fn quiesce(&self) -> Result<(), RuntimeError> {
        let attempt = self.begin_restart_quiesce()?;
        self.wait_quiesced_generation(attempt.generation()).await
    }
    /// Read-only evidence. PR 06 must validate current authority and the
    /// incarnation/receipt before admission; these rows are not permits.
    pub fn resume_intents(&self) -> Result<Vec<ResumeIntent>, RuntimeError> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let rows = store
            .with_database(|db| db.resume_intents())
            .map_err(error)?;
        rows.into_iter()
            .map(|row| ResumeIntent::decode(row).map_err(error))
            .collect()
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn admit_intent(
        &self,
        run: RunId,
        incarnation: String,
        parent: Option<RunId>,
        role: Role,
        prompt: &str,
        config: &RunConfig,
        history_only: bool,
        defer_registration: bool,
    ) -> Result<bool, RuntimeError> {
        self.admit_intent_with_snapshot(
            run,
            incarnation,
            parent,
            role,
            prompt,
            config,
            history_only,
            defer_registration,
            None,
        )
        .map(|(start, _)| start)
        .map_err(error)
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn admit_intent_with_snapshot(
        &self,
        run: RunId,
        incarnation: String,
        parent: Option<RunId>,
        role: Role,
        prompt: &str,
        config: &RunConfig,
        history_only: bool,
        defer_registration: bool,
        snapshot: Option<super::SnapshotAdmission<'_>>,
    ) -> Result<(bool, Option<storage::thread_index::SnapshotReceipt>), AdmissionError> {
        self.shared.quiesce.admit(
            ResumeIntent {
                version: 1,
                run_id: run,
                incarnation,
                parent_run_id: parent,
                role: role.name().into(),
                wait: ResumeWait::Admission,
                initial_input: (!history_only).then(|| DurableInput {
                    id: config
                        .initial_prompt_id
                        .clone()
                        .unwrap_or_else(|| "initial".into()),
                    text: prompt.into(),
                    trusted_user: config.initial_prompt_id.is_some(),
                    model_preference_update: crate::ModelPreferenceUpdate::Keep,
                }),
                inputs: Vec::new(),
                active: true,
                replay_secret_detected: false,
                resume_requested: false,
                stop_reason: None,
                checkpoint: None,
                snapshot: None,
                tool_intent: Vec::new(),
                provider_input: None,
                boundary_pending: false,
                responses_replay: Default::default(),
                compactions: Vec::new(),
                route_pins: Vec::new(),
            },
            self.shared.run_store.get(),
            defer_registration,
            snapshot,
        )
    }
    pub(crate) fn queue_intent_input(
        &self,
        run: RunId,
        input: DurableInput,
    ) -> Result<(), RuntimeError> {
        let execution = self.execution_snapshot(run)?;
        self.shared
            .quiesce
            .update(
                run,
                &execution.publication().incarnation(),
                self.shared.run_store.get(),
                |intent| {
                    if !intent.inputs.iter().any(|old| old.id == input.id) {
                        intent.inputs.push(input);
                    }
                },
            )
            .map_err(error)
    }
    pub(crate) fn note_intent_stop(
        &self,
        run: RunId,
        incarnation: &str,
        reason: StopReason,
    ) -> bool {
        // Invalidation is independent of the terminal intent write (which may
        // fail). This is a no-op before capture; after capture exec is forbidden
        // in memory before attempting either durable write.
        self.invalidate_active_restart_capture("terminal acceptance during capture");
        let queued = self.shared.quiesce.queued(run, incarnation);
        if let Err(error) =
            self.shared
                .quiesce
                .update(run, incarnation, self.shared.run_store.get(), |intent| {
                    if intent.stop_reason != Some(StopReason::CliDisconnected)
                        || reason == StopReason::Cancelled
                    {
                        intent.stop_reason = Some(reason);
                    }
                    intent.resume_requested = false;
                    if queued {
                        intent.active = false;
                    }
                })
        {
            self.shared
                .quiesce
                .fail_with(RuntimeError::RestartStorage { reason: error });
        }
        queued
    }
    /// The caller holds A/R and has fenced any unregistered execution out of
    /// registration. A registered execution must keep the strict update CAS.
    pub(crate) fn note_fenced_intent_stop(
        &self,
        run: RunId,
        incarnation: &str,
        reason: StopReason,
        registered: bool,
    ) -> bool {
        if registered {
            return self.note_intent_stop(run, incarnation, reason);
        }
        let queued = self.shared.quiesce.queued(run, incarnation);
        if let Err(error) = self.shared.quiesce.stop_unregistered(
            run,
            incarnation,
            self.shared.run_store.get(),
            reason,
        ) {
            self.shared
                .quiesce
                .fail_with(RuntimeError::RestartStorage { reason: error });
        }
        queued
    }
    pub(crate) fn end_intent(&self, run: RunId, incarnation: &str, reason: StopReason) {
        self.invalidate_active_restart_capture("internal terminal or owner loss during capture");
        if let Err(error) = self.shared.quiesce.retire_terminal(
            run,
            incarnation,
            self.shared.run_store.get(),
            reason,
        ) {
            self.shared
                .quiesce
                .fail_with(RuntimeError::RestartStorage { reason: error });
        }
    }
    /// Record provenance before the existing incarnation-fenced subtree stop.
    pub fn record_cli_disconnected(&self, run: RunId) -> Result<(), RuntimeError> {
        let execution = self.execution_snapshot(run)?;
        self.shared
            .quiesce
            .update(
                run,
                &execution.publication().incarnation(),
                self.shared.run_store.get(),
                |intent| {
                    intent.stop_reason = Some(StopReason::CliDisconnected);
                },
            )
            .map_err(error)
    }
}
