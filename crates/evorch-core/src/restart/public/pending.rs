//! Single owner of the post-audit, pre-admission operation. Observations can
//! be refreshed; the resolver argv is consumed exactly once.
use super::{
    local::{CommandPlan, protocol_mismatch_text},
    resolver::ResolveError,
    *,
};
use core_launcher::handoff::ProtocolMismatch;
use runtime::quiesce::HostCommandPermit;
use std::{borrow::Cow, time::Duration};
use tokio::{sync::watch, time::Instant};

const POST_RESOLVE_OBSERVATION_BUDGET: Duration = Duration::from_secs(10);
const POST_RESOLVE_OBSERVATIONS: usize = 5;
#[derive(Clone, Copy, Default)]
pub(super) struct ResolutionUpdate {
    id: Option<RestartId>,
    finished: Option<ResolutionCompletion>,
}

#[derive(Clone, Copy)]
enum ResolutionCompletion {
    Complete(AdminOutcome),
    AwaitRecovery,
}

pub(super) struct PendingResolution {
    binding: RestartBinding,
    result: watch::Receiver<ResolutionUpdate>,
}
impl PendingResolution {
    pub(super) fn new(binding: RestartBinding) -> (Self, watch::Sender<ResolutionUpdate>) {
        let (send, result) = watch::channel(ResolutionUpdate::default());
        (Self { binding, result }, send)
    }
    pub(super) fn owner(&self) -> &AdminId {
        &self.binding.operation_id
    }
    pub(super) fn join(
        &self,
        audit: RestartAuditBinding,
        mapping: HostCommandPermit,
    ) -> AdminContinuation {
        let mut result = self.result.clone();
        Box::pin(async move {
            let update = *result
                .wait_for(|u| u.id.is_some() || u.finished.is_some())
                .await
                .map_err(|_| failed())?;
            if let Some(id) = update.id {
                audit.bind(&public_id(id)?).await?;
            }
            // Sealing must not wait for a joiner that is itself waiting on
            // sealing/capture. Only the durable mapping needs this permit.
            drop(mapping);
            let finished = result
                .wait_for(|u| u.finished.is_some())
                .await
                .map_err(|_| failed())?
                .finished
                .expect("waited for completion");
            match finished {
                ResolutionCompletion::AwaitRecovery => {
                    Ok(AdminExecutionOutcome::AwaitRestartRecovery)
                }
                ResolutionCompletion::Complete(outcome) => {
                    Ok(AdminExecutionOutcome::Complete(outcome))
                }
            }
        })
    }
}

pub(super) struct ResolutionStart {
    pub(super) binding: RestartBinding,
    pub(super) proof: RecipeProof,
    pub(super) plan: CommandPlan,
    pub(super) revision: Revision,
    pub(super) lease: ResolutionLease,
}

enum ResolutionFailure {
    Command(ResolveError),
    ShutdownOrStop,
    LedgerUnavailable,
    ChildReapUnconfirmed,
    Catalog,
    Target(Option<ProtocolMismatch>),
    Admission(RestartRefusalReason),
}
impl ResolutionFailure {
    fn reason(&self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::Command(error) => error.reason(),
            Self::ShutdownOrStop => "cancelled",
            Self::LedgerUnavailable => "resolver child ledger unavailable",
            Self::ChildReapUnconfirmed => CHILD_REAP_REFUSAL,
            Self::Catalog => "target catalog changed or unavailable",
            Self::Target(None) => "target executable or handoff format incompatible",
            Self::Target(Some(mismatch)) => {
                return Cow::Owned(protocol_mismatch_text(*mismatch));
            }
            Self::Admission(_) => "restart admission changed or could not be confirmed",
        })
    }
    fn outcome(&self) -> AdminOutcome {
        match self {
            Self::Command(ResolveError::Cancelled) | Self::ShutdownOrStop => {
                AdminOutcome::Cancelled
            }
            Self::Command(ResolveError::Reap) => AdminOutcome::Unknown,
            Self::Catalog | Self::Admission(_) | Self::ChildReapUnconfirmed => {
                AdminOutcome::Conflict
            }
            _ => AdminOutcome::Failed,
        }
    }

    fn refusal(&self) -> RestartRefusalReason {
        use RestartRefusalReason::*;
        match self {
            Self::ShutdownOrStop | Self::Command(ResolveError::Cancelled) => ResolutionCancelled,
            Self::Command(ResolveError::TimedOut) => ResolutionDeadline,
            Self::Command(ResolveError::OutputLimit | ResolveError::InvalidOutput) => {
                ResolutionOutputInvalid
            }
            Self::ChildReapUnconfirmed | Self::Command(ResolveError::Reap) => ChildReapUnconfirmed,
            Self::Command(_) => ResolutionFailed,
            Self::LedgerUnavailable => AdmissionClosed,
            Self::Catalog => TargetChanged,
            Self::Target(_) => TargetExecutableChanged,
            Self::Admission(reason) => *reason,
        }
    }

    fn admission(error: AdminFailure) -> Self {
        match error.details {
            Some(ErrorDetails::RestartRefusal { reason }) => Self::Admission(reason),
            _ => Self::Admission(RestartRefusalReason::ObservationChanged),
        }
    }
}

impl PublicRestartCoordinator {
    pub(super) fn resolving<'a>(
        &self,
        state: &'a PublicState,
        binding: &RestartBinding,
        active: Option<RestartId>,
    ) -> Result<Option<&'a PendingResolution>, AdminFailure> {
        let Some(pending) = state
            .resolving
            .as_ref()
            .filter(|p| active.is_some() || p.result.has_changed().is_ok())
        else {
            return Ok(None);
        };
        if !same_conditions(&pending.binding, binding) {
            return Err(refused(
                RestartRefusalReason::ConditionsConflict,
                "a resolver with different target or interrupt conditions already owns the reservation",
            ));
        }
        Ok(Some(pending))
    }

    pub(super) async fn resolve_and_admit(
        &self,
        mut start: ResolutionStart,
        audit: RestartAuditBinding,
        result: watch::Sender<ResolutionUpdate>,
    ) -> Result<AdminExecutionOutcome, AdminFailure> {
        let decision = self.prepare_resolved(&mut start).await;
        let ResolutionStart { binding, lease, .. } = start;
        let (id, target, mapping) = match decision {
            Ok(promoted) => promoted,
            Err(failure) => {
                // Only bounded reasons (static, or two protocol numbers); no
                // process output, paths or argv.
                tracing::warn!(target: crate::logging::RESTART_DIAGNOSTIC_TARGET,
                    operation = %binding.operation_id.as_str(), target_id = %binding.target_id.as_str(),
                    reason = %failure.reason(), "restart resolver did not reach preparation");
                let outcome = failure.outcome();
                // Serialize refusal publication and reservation release with
                // join admission. An ACK must not miss the retained evidence.
                let _state = self.state.lock().unwrap();
                lease.record_refusal(failure.refusal());
                result.send_modify(|update| {
                    update.finished = Some(ResolutionCompletion::Complete(outcome))
                });
                drop(result);
                drop(lease);
                return Ok(AdminExecutionOutcome::Complete(outcome));
            }
        };
        drop(lease);
        let outcome = match self.bind_audit(id, audit, mapping).await {
            Ok(()) => {
                result.send_modify(|update| update.id = Some(id));
                self.finish_restart(id, target, Some(binding)).await
            }
            Err(error) => Err(error),
        };
        let finished = match &outcome {
            Ok(AdminExecutionOutcome::AwaitRestartRecovery) => ResolutionCompletion::AwaitRecovery,
            Ok(AdminExecutionOutcome::Complete(outcome)) => {
                ResolutionCompletion::Complete(*outcome)
            }
            Err(_) => ResolutionCompletion::Complete(AdminOutcome::Unknown),
        };
        result.send_modify(|update| update.finished = Some(finished));
        outcome
    }

    async fn prepare_resolved(
        &self,
        start: &mut ResolutionStart,
    ) -> Result<(RestartId, RestartTarget, HostCommandPermit), ResolutionFailure> {
        let cancel = start.lease.cancellation();
        tokio::select! {
            biased;
            _ = resolver::cancelled(cancel.clone()) => return Err(ResolutionFailure::ShutdownOrStop),
            checked = self.targets.recheck_catalog(&start.binding) => checked.map_err(|_| ResolutionFailure::Catalog)?,
        }
        let ledger = self
            .core
            .0
            .runtime
            .spawn_ledger()
            .ok_or(ResolutionFailure::LedgerUnavailable)?;
        if ledger.child_stats().unconfirmed != 0 {
            return Err(ResolutionFailure::ChildReapUnconfirmed);
        }
        let output = resolver::resolve(&start.plan.argv, start.plan.budget, ledger, cancel.clone())
            .await
            .map_err(ResolutionFailure::Command)?;
        // A changed revision does not authorize probing another config or
        // running a second resolver. The probe owns its own cancel/reap.
        tokio::select! {
            biased;
            _ = resolver::cancelled(cancel.clone()) => return Err(ResolutionFailure::ShutdownOrStop),
            checked = self.targets.recheck_catalog(&start.binding) => checked.map_err(|_| ResolutionFailure::Catalog)?,
        }
        let target = self
            .targets
            .preflight_resolved(
                &start.binding,
                &start.plan,
                &output,
                resolver::cancelled(cancel.clone()),
            )
            .await;
        if *cancel.borrow() {
            return Err(ResolutionFailure::ShutdownOrStop);
        }
        let target =
            target.map_err(|error| ResolutionFailure::Target(ProtocolMismatch::of(&error)))?;
        let deadline = Instant::now() + POST_RESOLVE_OBSERVATION_BUDGET;
        let admitted = tokio::select! {
            biased;
            _ = resolver::cancelled(cancel.clone()) => return Err(ResolutionFailure::ShutdownOrStop),
            result = tokio::time::timeout_at(deadline, self.admit_resolved(start, target.timeout(), deadline)) => result,
        };
        match admitted {
            Ok(Ok((id, mapping))) => Ok((id, target, mapping)),
            // Covers cancellation between the select poll and the synchronous
            // transition. A revoked lease cannot claim admission.
            _ if *cancel.borrow() => Err(ResolutionFailure::ShutdownOrStop),
            Ok(Err(failure)) => Err(failure),
            Err(_) => Err(ResolutionFailure::Admission(
                RestartRefusalReason::ObservationChanged,
            )),
        }
    }

    async fn admit_resolved(
        &self,
        start: &mut ResolutionStart,
        timeout: Duration,
        deadline: Instant,
    ) -> Result<(RestartId, HostCommandPermit), ResolutionFailure> {
        if self.has_unconfirmed_child_reap() {
            return Err(ResolutionFailure::ChildReapUnconfirmed);
        }
        // Changes to authority/member identity are refusals; ordinary progress
        // may reobserve. Preserve #883's baseline across the whole build.
        start.proof = self
            .observe_preflight(Some(&start.proof))
            .await
            .map_err(ResolutionFailure::admission)?;
        let mut fence = None;
        for n in 0..POST_RESOLVE_OBSERVATIONS {
            self.refresh_proof(&mut start.proof, &mut fence)
                .await
                .map_err(ResolutionFailure::admission)?;
            self.targets
                .recheck_catalog(&start.binding)
                .await
                .map_err(|_| ResolutionFailure::Catalog)?;
            // The original undisposed revision is still authoritative: admit
            // verifies it and emptiness under the same collector lock as #883.
            let (decision, progress, mapping) = {
                let mut state = self.state.lock().unwrap();
                if Instant::now() >= deadline {
                    return Err(ResolutionFailure::Admission(
                        RestartRefusalReason::ObservationChanged,
                    ));
                }
                let mapping = self.mapping_admission().map_err(|_| {
                    ResolutionFailure::Admission(RestartRefusalReason::AdmissionClosed)
                })?;
                let (decision, progress) = self.admit_proof(
                    &start.proof,
                    fence.as_ref(),
                    AdmissionConditions {
                        binding: &start.binding,
                        policy: preparation_policy(&start.binding, timeout),
                        undisposed: start.revision,
                        reservation: Some(&start.lease),
                    },
                );
                if let Ok(id) = decision.as_ref() {
                    Self::set_active(&mut state, start.binding.clone(), *id);
                }
                (decision, progress, mapping)
            };
            match decision {
                Ok(id) => return Ok((id, mapping)),
                Err(_) if self.has_unconfirmed_child_reap() => {
                    return Err(ResolutionFailure::ChildReapUnconfirmed);
                }
                Err(_) if progress && n + 1 < POST_RESOLVE_OBSERVATIONS => continue,
                Err(error) => return Err(ResolutionFailure::admission(error)),
            }
        }
        unreachable!("bounded admission loop returns its last decision")
    }
}
