//! A live direct parent may continue its finished child under the parent's
//! current authority. Saved history alone never renews execution authority.

use super::*;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use crate::{AgentInvocationContext, CorruptContextError, RunRestoreFailure};

/// Why a finished run served by the Claude Agent SDK backend cannot be continued. Its SDK
/// session, process group and transcript copy ended with the run (`release_agent_sdk_run`), and
/// the backend cannot yet start a session from saved history.
const SDK_FINISHED_RUN_BLOCKED: &str = "this run was served by the Claude Agent SDK backend and has finished; its SDK session ended with it and cannot be continued in this build (structured reseeding comes later). Start a new run or thread";

/// The same, while the end of the run's session is still being carried out: what the run holds
/// of it is going away and vouches for nothing yet.
const SDK_FINISHED_RUN_RELEASING: &str = "this run was served by the Claude Agent SDK backend and has just finished; its SDK session is still being released and cannot be continued in this build (structured reseeding comes later). Start a new run or thread";

/// Why `AgentRuntime::sdk_refusal` refuses. `SessionGone` is the one that is settled: the
/// router resolved the continuation to the SDK backend and the run's own session is not there to
/// continue, with one of the fixed reasons above. Everything else (a routing or probe failure,
/// a new run) carries a free-form message and says nothing about the session.
pub(super) enum SdkRefusal {
    SessionGone(&'static str),
    Other(String),
}

impl SdkRefusal {
    pub(super) fn into_reason(self) -> String {
        match self {
            Self::SessionGone(reason) => reason.to_owned(),
            Self::Other(reason) => reason,
        }
    }
}

/// Where a continuation of a finished run would run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SdkContinuation {
    /// Under the run's own ID, so the SDK needs the session the run still holds.
    InPlace,
    /// Its history under a new run ID, which never holds a session.
    NewRun,
}

/// What a continuation would send with, as the real one settles it: the category and model
/// choice of the request, and the project whose configuration routes it.
pub(super) struct SdkRoute<'a> {
    pub(super) category: Option<&'a str>,
    pub(super) preference: Option<&'a crate::ModelPreference>,
    pub(super) review_basis: Option<&'a crate::ReviewBasis>,
    pub(super) project_root: Option<&'a std::path::Path>,
}

impl<'a> SdkRoute<'a> {
    /// The route of a continuation that keeps what the run saved.
    pub(super) fn saved(descriptor: &'a RunRestoreDescriptor) -> Self {
        Self {
            category: descriptor.category.as_deref(),
            preference: descriptor.model_preference.as_ref(),
            review_basis: descriptor.review_basis.as_ref(),
            project_root: descriptor.project_root.as_deref(),
        }
    }
}

/// Whether a continuation may compose its project's model (the ones that go on to register a
/// run, as the real send does) or only look at one already composed (the reads that show whether
/// a finished child can continue, which must not start anything).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SdkProject {
    Compose,
    IfResolved,
}

/// Whether a run was cancelled, as far as its signal and published reason say.
pub(super) fn continuation_cancelled(entry: &RunEntry) -> bool {
    matches!(
        *entry.execution.cancel_tx.borrow(),
        crate::state::RunInterrupt::Cancel
    ) || entry.terminal_reason.as_deref() == Some(event_bus::CANCELLED_REASON)
}

/// [`continuation_cancelled`], or a cancellation whose signal a later `Stop` overwrote: the
/// execution's publication flag, which a `Stop` never clears, still says it.
pub(super) fn followup_cancelled(entry: &RunEntry) -> bool {
    continuation_cancelled(entry) || entry.execution.cancelled()
}

/// Whether the saved history of a finished child lets its parent continue it. One rule for
/// the renewal itself, its read-only availability checks and the decision to keep an SDK
/// session's copy for it.
pub(super) fn saved_child_history_restorable(
    record_restorable: bool,
    descriptor: &RunRestoreDescriptor,
) -> Result<(), String> {
    let history = descriptor.conversation_descriptor();
    if (record_restorable && history.restorable) || descriptor.renewable_ownership_only() {
        Ok(())
    } else {
        Err(history
            .non_restorable_reason
            .unwrap_or_else(|| "実行設定".into()))
    }
}

/// Whether the end of this finished run is the one that keeps its SDK session's copy for a
/// follow-up: a child that finished naturally with a history its parent can continue (the same
/// rule that decides to keep the copy).
fn ends_keeping_its_copy(
    record: &storage::RunContextRecord,
    descriptor: &RunRestoreDescriptor,
) -> bool {
    descriptor.parent_run_id.is_some()
        && record.terminal_phase == "Done"
        && saved_child_history_restorable(record.restorable, descriptor).is_ok()
}

impl AgentRuntime {
    fn continuation_model(
        &self,
        project_root: Option<&std::path::Path>,
        project: SdkProject,
    ) -> Option<Arc<dyn AgentModel>> {
        match (project, project_root) {
            (SdkProject::Compose, _) => Some(self.shared.model_for(&RunConfig {
                project_root: project_root.map(std::path::Path::to_path_buf),
                ..RunConfig::default()
            })),
            (SdkProject::IfResolved, None) => Some(Arc::clone(&self.shared.model)),
            (SdkProject::IfResolved, Some(root)) => self
                .shared
                .project_if_resolved(root)
                .map(|project| Arc::clone(&project.model)),
        }
    }

    /// Whether the saved, finished run `record` can still be continued, or why not. A run is
    /// refused only when its history holds an SDK answer, the router resolves the continuation
    /// to a profile served by the SDK backend (`route`: the same role, category, model choice
    /// and project the real send uses), and no session is there to continue: in place, the
    /// run's record is gone or its end is still under way; under a new ID, always. A record a
    /// stopped core kept (or an unfinished summary boundary) still continues in place, and every
    /// other continuation is unaffected. Nothing is pinned, restored or registered to find out.
    ///
    /// A project that is not composed yet (`SdkProject::IfResolved`) cannot be asked; the
    /// continuation itself asks it, so such a read judges nothing.
    pub(super) fn sdk_continuation_block(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        continuation: SdkContinuation,
        project: SdkProject,
    ) -> Result<(), String> {
        self.sdk_refusal(record, descriptor, route, continuation, project)
            .map_err(SdkRefusal::into_reason)
    }

    /// [`Self::sdk_continuation_block`], keeping what kind of refusal it is.
    fn sdk_refusal(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        continuation: SdkContinuation,
        project: SdkProject,
    ) -> Result<(), SdkRefusal> {
        use providers::provider::claude_agent_sdk::{holds_session_record, run_end_pending};
        if continuation == SdkContinuation::InPlace
            && !matches!(record.terminal_phase.as_str(), "Done" | "Error" | "Stopped")
        {
            return Ok(());
        }
        if !crate::compose::backend::answered_on_sdk(&descriptor.route_pins) {
            return Ok(());
        }
        let Ok(role) = Role::from_name(&descriptor.role) else {
            return Ok(());
        };
        let Some(model) = self.continuation_model(route.project_root, project) else {
            return Ok(());
        };
        // A new run is a fresh ID: it inherits the saved pins, not this run's session or health.
        let probe = match continuation {
            SdkContinuation::InPlace => record.run_id.clone(),
            SdkContinuation::NewRun => format!("{}:new-run", record.run_id),
        };
        let invocation = AgentInvocationContext {
            run_id: probe,
            category: route.category.map(str::to_owned),
            model_preference: route.preference.cloned(),
            review_basis: route.review_basis.cloned(),
            purpose: event_bus::RequestPurpose::Agent,
            ..AgentInvocationContext::default()
        };
        if !model
            .continuation_uses_sdk(&invocation, role, &descriptor.route_pins)
            .map_err(|error| SdkRefusal::Other(error.to_string()))?
        {
            return Ok(());
        }
        if continuation == SdkContinuation::NewRun {
            return Err(SdkRefusal::Other(SDK_FINISHED_RUN_BLOCKED.into()));
        }
        // Before the record is looked at: it is only about to go, or to be kept as the end settles.
        // A child that finished naturally and can be asked again is the one end that keeps its
        // copy (`finish_agent_sdk_run`): its ask is accepted and waits for the end to settle.
        if run_end_pending(&record.run_id) && !ends_keeping_its_copy(record, descriptor) {
            return Err(SdkRefusal::SessionGone(SDK_FINISHED_RUN_RELEASING));
        }
        match holds_session_record(&record.run_id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(SdkRefusal::SessionGone(SDK_FINISHED_RUN_BLOCKED)),
            Err(error) => Err(SdkRefusal::Other(format!(
                "the Claude Agent SDK session record could not be looked at ({}); {SDK_FINISHED_RUN_BLOCKED}",
                error.kind()
            ))),
        }
    }

    /// [`Self::sdk_continuation_block`] as the refusal of a restore.
    pub(super) fn refuse_finished_sdk_run(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        continuation: SdkContinuation,
    ) -> Result<(), RuntimeError> {
        self.sdk_refusal(record, descriptor, route, continuation, SdkProject::Compose)
            .map_err(|refusal| {
                // Only a wake a lane delivery is running names its refusal: it reaches the lane's
                // Failed report through the delivery's own scope, never through this error.
                if let SdkRefusal::SessionGone(reason) = &refusal {
                    crate::lane_delivery::note_lane_wake_refusal(&record.run_id, reason);
                }
                RuntimeError::RunRestoreFailed {
                    run_id: record.run_id.clone(),
                    reason: RunRestoreFailure::UnsupportedConfig(refusal.into_reason()),
                }
            })
    }

    /// Operator stops hold until the thread root is resumed; cancellation discards.
    pub(super) fn continuation_refusal(
        &self,
        run_id: RunId,
        entry: Option<&RunEntry>,
    ) -> Option<RunRestoreFailure> {
        if self.operator_stopped(run_id) {
            return Some(RunRestoreFailure::StoppedByOperator);
        }
        entry
            .is_some_and(continuation_cancelled)
            .then_some(RunRestoreFailure::Cancelled)
    }

    /// Whether `run`, a direct child that has just finished naturally with a terminal
    /// snapshot (`receipt`) saved, can be asked again: the same saved-history conditions
    /// that let its parent continue it (see [`Self::continuation_availability`]). Reads saved
    /// state only and takes no runtime lock.
    pub(crate) fn sdk_followup_eligible(
        &self,
        run: RunId,
        receipt: &storage::RunContextReceipt,
    ) -> bool {
        let Some(store) = self.shared.run_store.get() else {
            return false;
        };
        let Ok(Some(record)) = store.restore_record(run) else {
            return false;
        };
        if !receipt.matches(&record) || record.terminal_phase != "Done" {
            return false;
        }
        let Ok(descriptor) = serde_json::from_str::<RunRestoreDescriptor>(&record.config_json)
        else {
            return false;
        };
        descriptor.parent_run_id.is_some()
            && saved_child_history_restorable(record.restorable, &descriptor).is_ok()
    }

    /// Restore a child's saved history for its live parent. Ownership-only
    /// records are renewed with the parent's current permit, and interrupted
    /// tool calls are reported as outcome-unknown instead of refusing the child.
    pub(super) fn renewed_child_state(
        &self,
        bundle: &storage::thread_index::SnapshotBundle,
        descriptor: &RunRestoreDescriptor,
    ) -> Result<RestoredState, RuntimeError> {
        let record = &bundle.record;
        let run =
            record
                .run_id
                .parse::<RunId>()
                .map_err(|error| RuntimeError::RunRestoreFailed {
                    run_id: record.run_id.clone(),
                    reason: RunRestoreFailure::CorruptContext(CorruptContextError::run_identity(
                        error,
                    )),
                })?;
        self.ensure_replay_allowed(run)?;
        self.deny_deleted_run(&record.run_id).map_err(|deleted| {
            RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::ThreadDeleted(deleted),
            }
        })?;
        self.refuse_finished_sdk_run(
            record,
            descriptor,
            &SdkRoute::saved(descriptor),
            SdkContinuation::InPlace,
        )?;
        saved_child_history_restorable(record.restorable, descriptor).map_err(|reason| {
            RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::UnsupportedConfig(reason),
            }
        })?;
        RestoredState::for_conversation_bundle(bundle)
    }

    /// Whether `parent` could continue its finished `child` with a message now,
    /// or why not. This reads saved state only and changes nothing.
    pub(crate) fn continuation_availability(
        &self,
        parent: RunId,
        child: RunId,
    ) -> Result<(), String> {
        self.deny_deleted_run(&child.to_string())
            .map_err(|deleted| deleted.to_string())?;
        {
            let runs = lock_runs(&self.shared.runs);
            if let Some(reason) = self.continuation_refusal(child, runs.get(&child)) {
                return Err(reason.to_string());
            }
            if runs
                .get(&child)
                .is_some_and(|entry| entry.parent != Some(parent))
            {
                return Err("child belongs to another parent".into());
            }
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| RunRestoreFailure::StorageNotConfigured.to_string())?;
        let record = store
            .restore_record(child)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| RunRestoreFailure::MissingContext.to_string())?;
        let descriptor: RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).map_err(|error| error.to_string())?;
        self.sdk_continuation_block(
            &record,
            &descriptor,
            &SdkRoute::saved(&descriptor),
            SdkContinuation::InPlace,
            SdkProject::IfResolved,
        )?;
        saved_child_history_restorable(record.restorable, &descriptor)
    }
}

impl AgentRuntime {
    /// Read-only counterpart of individual restore for an observed direct child.
    /// The send itself still revalidates all guards and fences.
    pub(super) fn saved_child_continuation_availability(
        &self,
        parent: RunId,
        child: RunId,
    ) -> Result<(), String> {
        let run = child.to_string();
        self.deny_deleted_run(&run)
            .map_err(|error| error.to_string())?;
        self.ensure_no_saved_compaction(child)
            .map_err(|error| error.to_string())?;
        {
            let intents = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if intents.get(&parent).is_some_and(|i| i.cancelled)
                || intents.get(&child).is_some_and(|i| i.cancelled)
            {
                return Err(RunRestoreFailure::Cancelled.to_string());
            }
            if intents
                .get(&child)
                .is_some_and(|i| i.paused_recovery.is_some())
            {
                return Err("run belongs to a paused recovery component".into());
            }
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| RunRestoreFailure::StorageNotConfigured.to_string())?;
        let replay_allowed = store
            .with_database(|db| {
                db.resume_intent(&run)?
                    .as_ref()
                    .map(storage::resume_intent::validate_replay)
                    .transpose()
                    .map(|allowed| allowed.unwrap_or(true))
            })
            .map_err(|_| "保存された再開情報を確認できません")?;
        if !replay_allowed {
            return Err(storage::resume_intent::REPLAY_SECRET_REASON.into());
        }
        if let Some(reason) =
            self.continuation_refusal(child, lock_runs(&self.shared.runs).get(&child))
        {
            return Err(reason.to_string());
        }
        let bundle = store
            .restore_bundle(child)
            .map_err(|_| "保存された子の履歴を読み込めません")?
            .ok_or_else(|| RunRestoreFailure::MissingContext.to_string())?;
        let record = &bundle.record;
        let descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
            .map_err(|_| "保存された子の設定を読み込めません")?;
        if record.parent_run_id.as_deref() != Some(parent.to_string().as_str())
            || descriptor.parent_run_id != Some(parent)
            || descriptor.role != record.role
        {
            return Err("child belongs to another parent or its identity changed".into());
        }
        self.reject_nested_orchestrator(record, &descriptor)
            .map_err(|error| error.to_string())?;
        self.sdk_continuation_block(
            record,
            &descriptor,
            &SdkRoute::saved(&descriptor),
            SdkContinuation::InPlace,
            SdkProject::IfResolved,
        )?;
        saved_child_history_restorable(record.restorable, &descriptor)?;
        RestoredState::for_conversation_bundle(&bundle)
            .map(|_| ())
            .map_err(|_| "保存された子の履歴を復元できません".into())
    }
}
