//! A live direct parent may continue its finished child under the parent's
//! current authority. Saved history alone never renews execution authority.
//! A child whose SDK session ended with it is continued only by the parent's own send, from one
//! host summary that starts a new session (ADR 0048, host summary boundary of a finished run).

use super::*;
use crate::lane_delivery::LaneWakeTarget;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use crate::{AgentInvocationContext, CorruptContextError, RunRestoreFailure};

use crate::sdk_finished::{BLOCKED, NEW_RUN, RELEASING};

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

/// Who a finished child is restored for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildEntry {
    /// A send by the current execution of its live direct parent.
    ParentSend,
    /// Anything else: a report or notice held for the child, an answer, the public send API.
    Other,
}

/// How a finished child can be continued, as far as its saved state says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildContinuation {
    /// An ordinary restore: its own SDK session is there to continue, or it needs none.
    Ordinary,
    /// [`FirstRequestGate::ProvenUnsent`]: an ordinary restore, of a run the SDK has never seen.
    ProvenUnsent,
    /// A host summary starts a new session, which only its parent's own send does.
    Summary,
    /// A parent's send to its SDK child saved mid-run with its session record: restored under the
    /// evidence of its stop, which its own loop judges (ADR 0048, case (2)). Never saved.
    SdkCheckpoint,
    /// Its project is not composed yet, so nothing was judged: the send judges.
    Unjudged,
}

/// Where a continuation of a finished run would run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SdkContinuation {
    /// Under the run's own ID, so the SDK needs the session the run still holds.
    InPlace,
    /// Its history under a new run ID, which never holds a session.
    NewRun,
}

/// What the gate of a run's first SDK request says about its continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FirstRequestGate {
    /// Nothing the gate refuses: the continuation goes on to its own checks.
    Passed,
    /// The run's saved record of a reasoning effort refused before anything of it was ever sent
    /// to its SDK session is the one of this very history: the SDK has never seen the run, so
    /// the continuation is an ordinary first request. The record is still to be consumed by the
    /// admission.
    ProvenUnsent,
    /// No answer to anything of the run was adopted into its history (whether none arrived or one
    /// was discarded first), it holds no checkpoint, no session record and no proof that nothing
    /// was sent: a root in this state is continued as a finished run, from a host summary that
    /// marks its inputs as possible duplicates.
    Unanswered,
    /// No adopted answer, no checkpoint and no proof that nothing was sent, while the run's end
    /// is still under way: its session record says nothing yet, so nothing is done until the end
    /// is over.
    Releasing,
}

/// What a restore of a root run that is not refused goes on as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RootContinuation {
    Ordinary,
    /// [`FirstRequestGate::ProvenUnsent`].
    ProvenUnsent,
    /// A finished run continued from a host summary; `unanswered_first` is that of
    /// [`crate::sdk_finished::FinishedPlan`].
    Finished {
        basis: crate::sdk_finished::Basis,
        unanswered_first: bool,
    },
}

/// Whether the saved `record` of a finished run holds the proof that nothing of the run was
/// ever sent to its SDK session (see [`crate::restore::SdkUnsentFirst`]): an Error end that
/// carries the record, whose history is the one the record was written with and holds no answer
/// and no compaction. The caller has already established that the run answered nowhere on the SDK
/// backend, that the continuation goes to the SDK in place and that no session record exists.
fn proven_unsent_first(
    record: &storage::RunContextRecord,
    descriptor: &RunRestoreDescriptor,
) -> bool {
    let Some(saved) = &descriptor.sdk_unsent_first else {
        return false;
    };
    if record.terminal_phase != "Error" {
        return false;
    }
    let Ok(messages) = serde_json::from_str::<Vec<providers::Message>>(&record.messages_json)
    else {
        return false;
    };
    let uncompacted =
        serde_json::from_str::<Vec<crate::CompactionCheckpoint>>(&record.checkpoints_json)
            .is_ok_and(|checkpoints| checkpoints.is_empty());
    uncompacted
        && crate::restore::holds_no_answer(&messages)
        && saved.matches(&record.run_id, &messages)
}

fn session_record_unread(
    error: &providers::provider::claude_agent_sdk::RecordProbeError,
) -> String {
    format!(
        "the Claude Agent SDK session record could not be looked at ({}); {BLOCKED}",
        error.kind()
    )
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

/// How a restore of a finished root run was asked for: a message of its user, a resume, a lane
/// delivery's wake, or any other delivery (a retained wait).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FinishedEntry {
    Input,
    Resume {
        /// The number of the stop refusal it confirms, if it confirms one.
        refusal: Option<u64>,
        /// It is the user's explicit Continue with an empty composer.
        confirms: bool,
    },
    Wake,
    Delivery,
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

    /// Whether the saved, finished run `record` can still be continued from its own SDK session,
    /// or why not. A run is refused only when its history holds an SDK answer, the router
    /// resolves the continuation to a profile served by the SDK backend (`route`: the same role,
    /// category, model choice and project the real send uses), and no session is there to
    /// continue: in place, the run's record is gone or its end is still under way; under a new
    /// ID, always. A record a stopped core kept (or an unfinished summary boundary) still
    /// continues in place, and every other continuation is unaffected. Nothing is pinned,
    /// restored or registered to find out.
    ///
    /// A project that is not composed yet (`SdkProject::IfResolved`) cannot be asked; the
    /// continuation itself asks it, so such a read judges nothing.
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
        if !self.continuation_goes_to_sdk(record, descriptor, route, continuation, project)? {
            return Ok(());
        }
        if continuation == SdkContinuation::NewRun {
            return Err(SdkRefusal::Other(NEW_RUN.into()));
        }
        // Before the record is looked at: it is only about to go, or to be kept as the end settles.
        // A child that finished naturally and can be asked again is the one end that keeps its
        // copy (`finish_agent_sdk_run`): its ask is accepted and waits for the end to settle.
        if run_end_pending(&record.run_id) && !ends_keeping_its_copy(record, descriptor) {
            return Err(SdkRefusal::SessionGone(RELEASING));
        }
        match holds_session_record(&record.run_id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(SdkRefusal::SessionGone(BLOCKED)),
            Err(error) => Err(SdkRefusal::Other(session_record_unread(&error))),
        }
    }

    /// Whether the router resolves the continuation of `record` (the same role, category, model
    /// choice and project the real send uses) to a profile served by the SDK backend.
    fn continuation_goes_to_sdk(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        continuation: SdkContinuation,
        project: SdkProject,
    ) -> Result<bool, SdkRefusal> {
        let Ok(role) = Role::from_name(&descriptor.role) else {
            return Ok(false);
        };
        let Some(model) = self.continuation_model(route.project_root, project) else {
            return Ok(false);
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
        model
            .continuation_uses_sdk(&invocation, role, &descriptor.route_pins)
            .map_err(|error| SdkRefusal::Other(error.to_string()))
    }

    /// The gate of a finished run whose first SDK request was never answered: its saved history
    /// holds no answer to anything (or only what a checkpoint stands for), so the SDK provider
    /// would judge it a history it never saw and send the request again, while the request may
    /// have been sent. Such a history without a checkpoint is left to a root's continuation in
    /// place ([`FirstRequestGate::Unanswered`]); with one, or under a new run ID, it is refused.
    /// In place only a run that holds no session record is judged, and only a finished one
    /// (Done, Error or Stopped): a restore of any other state is left as it was.
    pub(super) fn refuse_unproven_first_sdk_request(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        continuation: SdkContinuation,
    ) -> Result<FirstRequestGate, RuntimeError> {
        use providers::provider::claude_agent_sdk::{holds_session_record, run_end_pending};
        if crate::sdk_finished::phase_of(&record.terminal_phase).is_none()
            || crate::compose::backend::answered_on_sdk(&descriptor.route_pins)
        {
            return Ok(FirstRequestGate::Passed);
        }
        let Ok(messages) = serde_json::from_str::<Vec<providers::Message>>(&record.messages_json)
        else {
            return Ok(FirstRequestGate::Passed);
        };
        let answered = !crate::restore::holds_no_answer(&messages);
        let checkpoints =
            serde_json::from_str::<Vec<crate::CompactionCheckpoint>>(&record.checkpoints_json);
        let compacted = checkpoints
            .as_ref()
            .is_ok_and(|checkpoints| !checkpoints.is_empty());
        if answered && !compacted {
            return Ok(FirstRequestGate::Passed);
        }
        if !matches!(
            self.continuation_goes_to_sdk(
                record,
                descriptor,
                route,
                continuation,
                SdkProject::Compose
            ),
            Ok(true)
        ) {
            return Ok(FirstRequestGate::Passed);
        }
        if continuation == SdkContinuation::InPlace {
            // Unreadable checkpoints are not "no checkpoint".
            let unanswered =
                !answered && checkpoints.is_ok_and(|checkpoints| checkpoints.is_empty());
            let proven = proven_unsent_first(record, descriptor);
            // Before the record is looked at: it is only about to go, or to be kept.
            if unanswered && !proven && run_end_pending(&record.run_id) {
                return Ok(FirstRequestGate::Releasing);
            }
            if !matches!(holds_session_record(&record.run_id), Ok(false)) {
                return Ok(FirstRequestGate::Passed);
            }
            if proven {
                return Ok(FirstRequestGate::ProvenUnsent);
            }
            if unanswered {
                return Ok(FirstRequestGate::Unanswered);
            }
        }
        Err(RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: RunRestoreFailure::UnsupportedConfig(
                crate::sdk_finished::first_request_unproven(
                    continuation == SdkContinuation::NewRun,
                ),
            ),
        })
    }

    /// What a restore of the root run `record` by `entry` goes on as: the continuation this build
    /// makes from a host summary (on what basis), or, when the run needs none (it holds its
    /// session, or the SDK backend does not serve it), an ordinary restore as the first-request
    /// gate judges it. A finished run whose SDK answered it and whose session is gone, and one
    /// that got no adopted answer to its first request, are continued that way. A refusal is
    /// the one of the entry: a message of the root's user, the user's own Continue or the user's
    /// confirmation of a stop continue the run; a lane delivery that carries an input of the lane
    /// root's lead continues only one the SDK backend answered; every other delivery (another
    /// lane wake, a retained wait, an internal or deferred resume that confirms nothing) is
    /// refused with what the user can do instead.
    ///
    /// `deferred` is the refusal an input over a staged boundary got before this: it stands
    /// unless the run is continued as a message of its user, because only that takes up the
    /// pending record the refusal came from.
    pub(super) fn finished_root_basis(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        entry: FinishedEntry,
        deferred: Option<RuntimeError>,
    ) -> Result<RootContinuation, RuntimeError> {
        use crate::sdk_finished::Basis;
        let failed = |reason: String| RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: RunRestoreFailure::UnsupportedConfig(reason),
        };
        let (refusal, unanswered_first) = match self.sdk_refusal(
            record,
            descriptor,
            route,
            SdkContinuation::InPlace,
            SdkProject::Compose,
        ) {
            Ok(()) => match self.refuse_unproven_first_sdk_request(
                record,
                descriptor,
                route,
                SdkContinuation::InPlace,
            ) {
                Ok(FirstRequestGate::Unanswered) => (SdkRefusal::SessionGone(BLOCKED), true),
                Ok(FirstRequestGate::Releasing) => (SdkRefusal::SessionGone(RELEASING), true),
                Ok(FirstRequestGate::Passed) => {
                    return deferred.map_or(Ok(RootContinuation::Ordinary), Err);
                }
                Ok(FirstRequestGate::ProvenUnsent) => {
                    return deferred.map_or(Ok(RootContinuation::ProvenUnsent), Err);
                }
                Err(error) => return Err(deferred.unwrap_or(error)),
            },
            Err(refusal) => (refusal, false),
        };
        let continued = matches!(&refusal, SdkRefusal::SessionGone(reason) if *reason == BLOCKED);
        let finished = |basis| RootContinuation::Finished {
            basis,
            unanswered_first,
        };
        // Only a lane wake that could continue the run is judged by its lane inputs.
        let lane_wake = if continued
            && matches!(entry, FinishedEntry::Wake)
            && !unanswered_first
            && deferred.is_none()
            // A started continuation is redone by the user's Continue alone.
            && !matches!(
                providers::provider::claude_agent_sdk::staged_of(&record.run_id),
                Ok(Some(_))
            ) {
            self.lane_wake_target_input(&record.run_id)
        } else {
            LaneWakeTarget::NoCandidate
        };
        match (continued, entry) {
            (true, FinishedEntry::Input) => Ok(finished(Basis::Input)),
            (true, FinishedEntry::Resume { refusal, confirms }) => {
                if let Some(deferred) = deferred {
                    return Err(deferred);
                }
                // A continuation that was started and never taken over is redone once, by the
                // user's Continue alone.
                if let Ok(Some(staged)) =
                    providers::provider::claude_agent_sdk::staged_of(&record.run_id)
                {
                    return if staged.redone {
                        Err(failed(staged.refusal))
                    } else if confirms {
                        Ok(finished(Basis::Redo))
                    } else {
                        Err(failed(crate::sdk_finished::STAGED_REFUSED.into()))
                    };
                }
                match refusal {
                    Some(refusal) => Ok(finished(Basis::Confirmed(refusal))),
                    None if confirms => Ok(finished(Basis::Continue)),
                    None => Err(failed(crate::sdk_finished::UNCONFIRMED_CONTINUE.into())),
                }
            }
            (true, FinishedEntry::Wake) if matches!(lane_wake, LaneWakeTarget::Eligible(_)) => {
                Ok(finished(Basis::Lane))
            }
            _ => {
                if let LaneWakeTarget::Ineligible(reason) = lane_wake {
                    crate::lane_delivery::note_lane_wake_refusal(&record.run_id, reason);
                    return Err(failed(reason.into()));
                }
                if let Some(deferred) = deferred {
                    return Err(deferred);
                }
                // Only a wake a lane delivery is running names its refusal: it reaches the lane's
                // Failed report through the delivery's own scope, never through this error.
                if let SdkRefusal::SessionGone(reason) = &refusal {
                    crate::lane_delivery::note_lane_wake_refusal(&record.run_id, reason);
                }
                Err(failed(refusal.into_reason()))
            }
        }
    }

    /// [`Self::sdk_refusal`] as the refusal of a restore.
    pub(super) fn refuse_finished_sdk_run(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        continuation: SdkContinuation,
    ) -> Result<(), RuntimeError> {
        self.sdk_refusal(record, descriptor, route, continuation, SdkProject::Compose)
            .map_err(|refusal| Self::restore_refusal(record, refusal))
    }

    fn restore_refusal(record: &storage::RunContextRecord, refusal: SdkRefusal) -> RuntimeError {
        // Only a wake a lane delivery is running names its refusal: it reaches the lane's
        // Failed report through the delivery's own scope, never through this error.
        if let SdkRefusal::SessionGone(reason) = &refusal {
            crate::lane_delivery::note_lane_wake_refusal(&record.run_id, reason);
        }
        RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: RunRestoreFailure::UnsupportedConfig(refusal.into_reason()),
        }
    }

    /// The first-request gate of a finished child (the root's is
    /// [`Self::refuse_unproven_first_sdk_request`]): `Ok(None)` goes on to the child's own
    /// checks, and `Ok(Some(_))` settles that it is restored without a summary. A child with no adopted
    /// answer to its first SDK request and no session record is not restored, unless nothing of
    /// it was provably sent: the provider would send that request again.
    fn child_first_request(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        project: SdkProject,
    ) -> Result<Option<ChildContinuation>, String> {
        use providers::provider::claude_agent_sdk::{holds_session_record, run_end_pending};
        if crate::sdk_finished::phase_of(&record.terminal_phase).is_none()
            || crate::compose::backend::answered_on_sdk(&descriptor.route_pins)
        {
            return Ok(None);
        }
        let messages: Vec<providers::Message> = serde_json::from_str(&record.messages_json)
            .map_err(|_| crate::sdk_finished::inconsistent("its saved history cannot be read"))?;
        let checkpoints: Vec<crate::CompactionCheckpoint> =
            serde_json::from_str(&record.checkpoints_json).map_err(|_| {
                crate::sdk_finished::inconsistent("its saved checkpoints cannot be read")
            })?;
        if !crate::restore::holds_no_answer(&messages) && checkpoints.is_empty() {
            return Ok(None);
        }
        if !self
            .continuation_goes_to_sdk(record, descriptor, route, SdkContinuation::InPlace, project)
            .map_err(SdkRefusal::into_reason)?
        {
            return Ok(Some(ChildContinuation::Ordinary));
        }
        let proven = proven_unsent_first(record, descriptor);
        // Before the record is looked at: it is only about to go, or to be kept.
        if !proven && run_end_pending(&record.run_id) {
            return Err(RELEASING.into());
        }
        match holds_session_record(&record.run_id) {
            Ok(true) => Ok(None),
            Ok(false) if proven => Ok(Some(ChildContinuation::ProvenUnsent)),
            Ok(false) => Err(crate::sdk_finished::first_request_unproven(false)),
            Err(error) => Err(session_record_unread(&error)),
        }
    }

    /// How a parent's send would continue its child saved mid-run (`Checkpoint`), when it goes to
    /// the SDK backend: its session record says it is an SDK child. `Ok(None)` leaves the child to
    /// the judgement it had.
    fn sdk_checkpoint_child(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        route: &SdkRoute<'_>,
        project: SdkProject,
    ) -> Result<Option<ChildContinuation>, String> {
        use providers::provider::claude_agent_sdk::{holds_session_record, run_end_pending};
        if !self
            .continuation_goes_to_sdk(record, descriptor, route, SdkContinuation::InPlace, project)
            .map_err(SdkRefusal::into_reason)?
        {
            return Ok(None);
        }
        // Without the record of a first SDK answer, only a session record says the child is the
        // SDK's, so a missing or unreadable one refuses nothing here.
        let answered = crate::compose::backend::answered_on_sdk(&descriptor.route_pins);
        if run_end_pending(&record.run_id) {
            return if answered {
                Err(RELEASING.into())
            } else {
                Ok(None)
            };
        }
        match holds_session_record(&record.run_id) {
            Ok(true) => Ok(Some(ChildContinuation::SdkCheckpoint)),
            Ok(false) if answered => Err(crate::sdk_entry::checkpoint_child_without_record(
                &record.run_id,
            )),
            Err(error) if answered => Err(session_record_unread(&error)),
            Ok(false) | Err(_) => Ok(None),
        }
    }

    /// Whether a parent's send may take up the summary this core refused for the child's old
    /// session's stop: the core holds that refusal and the child still goes to the SDK backend.
    /// What the hold may be used for is judged by the restored loop and the provider.
    pub(super) fn sdk_held_retry(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        entry: ChildEntry,
        judged: ChildContinuation,
    ) -> bool {
        entry == ChildEntry::ParentSend
            && judged == ChildContinuation::Ordinary
            && crate::sdk_finished::phase_of(&record.terminal_phase).is_some()
            && providers::provider::claude_agent_sdk::current_refusal(&record.run_id).is_some()
            && matches!(
                self.continuation_goes_to_sdk(
                    record,
                    descriptor,
                    &SdkRoute::saved(descriptor),
                    SdkContinuation::InPlace,
                    SdkProject::Compose,
                ),
                Ok(true)
            )
    }

    /// How the finished child `record` would be continued by `entry`, or why not. Nothing is
    /// written: the send that continues it and the reads that show whether it can share this.
    /// The old session's stop is the send's own to judge.
    fn child_continuation(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        entry: ChildEntry,
        project: SdkProject,
    ) -> Result<ChildContinuation, String> {
        use providers::provider::claude_agent_sdk::run_end_pending;
        let route = SdkRoute::saved(descriptor);
        if project == SdkProject::IfResolved
            && self
                .continuation_model(route.project_root, project)
                .is_none()
        {
            return Ok(ChildContinuation::Unjudged);
        }
        // A root restored for a delivery keeps the root's own handling.
        if descriptor.parent_run_id.is_some()
            && let Some(judged) = self.child_first_request(record, descriptor, &route, project)?
        {
            return Ok(judged);
        }
        if entry == ChildEntry::ParentSend
            && descriptor.parent_run_id.is_some()
            && record.terminal_phase == "Checkpoint"
            && let Some(judged) = self.sdk_checkpoint_child(record, descriptor, &route, project)?
        {
            return Ok(judged);
        }
        let Err(refusal) = self.sdk_refusal(
            record,
            descriptor,
            &route,
            SdkContinuation::InPlace,
            project,
        ) else {
            return Ok(ChildContinuation::Ordinary);
        };
        if entry != ChildEntry::ParentSend
            || descriptor.parent_run_id.is_none()
            || !matches!(refusal, SdkRefusal::SessionGone(BLOCKED))
        {
            return Err(refusal.into_reason());
        }
        // An end under way reclaims the run's directory, and would remove a mark written now.
        if run_end_pending(&record.run_id) {
            return Err(RELEASING.into());
        }
        // A spent non-human allowance refuses before anything of the message is recorded.
        if descriptor.sdk_unattended_boundary {
            return Err(crate::sdk_entry::unattended_refusal(
                &record.run_id,
                crate::sdk_entry::UnattendedEntry::ParentSend,
            ));
        }
        Ok(ChildContinuation::Summary)
    }

    /// Whether a parent's own send could continue its finished child, as far as saved state
    /// says.
    fn parent_send_block(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
    ) -> Result<(), String> {
        self.child_continuation(
            record,
            descriptor,
            ChildEntry::ParentSend,
            SdkProject::IfResolved,
        )
        .map(drop)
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
        self.renew_child(bundle, descriptor, ChildEntry::Other)
            .map(|(restored, _, _)| restored)
    }

    /// [`Self::renewed_child_state`] for `entry`, with the basis of the host summary that the
    /// continuation needs, if it needs one, and what the child was judged to be.
    pub(super) fn renew_child(
        &self,
        bundle: &storage::thread_index::SnapshotBundle,
        descriptor: &RunRestoreDescriptor,
        entry: ChildEntry,
    ) -> Result<
        (
            RestoredState,
            Option<crate::sdk_finished::Basis>,
            ChildContinuation,
        ),
        RuntimeError,
    > {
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
        let refused = |reason| RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: RunRestoreFailure::UnsupportedConfig(reason),
        };
        let judged = self
            .child_continuation(record, descriptor, entry, SdkProject::Compose)
            .map_err(refused)?;
        saved_child_history_restorable(record.restorable, descriptor).map_err(refused)?;
        let mut restored = RestoredState::for_conversation_bundle(bundle)?;
        // Kept, so that a second refusal before anything is sent is recorded again.
        restored.sdk_unsent_basis = judged == ChildContinuation::ProvenUnsent;
        let basis =
            (judged == ChildContinuation::Summary).then_some(crate::sdk_finished::Basis::Input);
        Ok((restored, basis, judged))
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
        self.parent_send_block(&record, &descriptor)?;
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
        self.parent_send_block(record, &descriptor)?;
        saved_child_history_restorable(record.restorable, &descriptor)?;
        RestoredState::for_conversation_bundle(&bundle)
            .map(|_| ())
            .map_err(|_| "保存された子の履歴を復元できません".into())
    }
}

#[cfg(test)]
mod proof_tests {
    use super::*;
    use crate::restore::SdkUnsentFirst;
    use providers::{ContentBlock, Message, Role};

    fn text(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn descriptor(saved: Option<SdkUnsentFirst>) -> RunRestoreDescriptor {
        let mut descriptor: RunRestoreDescriptor = serde_json::from_value(serde_json::json!({
            "role": "worker",
            "name": null,
            "parent_run_id": null,
            "interactive": true,
            "keep_alive": true,
            "category": null,
            "load_skills": [],
            "model_preference": null,
            "restorable": true,
            "non_restorable_reason": null,
        }))
        .unwrap();
        descriptor.sdk_unsent_first = saved;
        descriptor
    }

    fn record(phase: &str, messages: &[Message], checkpoints: &str) -> storage::RunContextRecord {
        storage::RunContextRecord {
            run_id: "run-1".into(),
            role: "worker".into(),
            name: "run-1".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: serde_json::to_string(messages).unwrap(),
            checkpoints_json: checkpoints.into(),
            terminal_phase: phase.into(),
            restorable: true,
            updated_at_ns: 0,
            host_inputs_json: "[]".into(),
        }
    }

    // Given: the history an effort refusal left (a system and a user message) and its record
    // When: the proof is asked of the saved run, as it stands and with each condition broken
    // Then: it holds only for an Error end whose history is the one recorded, holds no answer and
    //       no compaction, and which carries a record of the same run
    #[test]
    fn the_proof_holds_only_for_the_history_it_was_recorded_with() {
        let history = vec![text(Role::System, "s"), text(Role::User, "hello")];
        let saved = SdkUnsentFirst::of("run-1", &history);
        let proven = |phase: &str, messages: &[Message], checkpoints: &str, saved: Option<_>| {
            proven_unsent_first(&record(phase, messages, checkpoints), &descriptor(saved))
        };

        assert!(proven("Error", &history, "[]", saved.clone()));
        assert!(
            !proven("Done", &history, "[]", saved.clone()),
            "not an Error end"
        );
        assert!(!proven("Error", &history, "[]", None), "no record");
        assert!(
            !proven("Error", &history, "not json", saved.clone()),
            "unreadable checkpoints"
        );
        let checkpoint = serde_json::json!([{"range": [0, 1], "summary": "s"}]).to_string();
        assert!(
            !proven("Error", &history, &checkpoint, saved.clone()),
            "a compaction or an unreadable one"
        );
        let mut answered = history.clone();
        answered.push(text(Role::Assistant, "answer"));
        let answered_record = SdkUnsentFirst::of("run-1", &answered);
        assert!(
            !proven("Error", &answered, "[]", answered_record),
            "an answer"
        );
        let mut grown = history.clone();
        grown.push(text(Role::User, "more"));
        assert!(
            !proven("Error", &grown, "[]", saved.clone()),
            "another history"
        );
        let other = SdkUnsentFirst::of("run-2", &history);
        assert!(!proven("Error", &history, "[]", other), "another run");
    }
}
